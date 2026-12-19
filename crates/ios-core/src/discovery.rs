use std::collections::HashMap;
#[cfg(feature = "mdns")]
use std::time::{Duration, Instant};

use crate::mux::MuxClient;
use tokio_stream::Stream;

use crate::error::CoreError;

#[cfg(feature = "mdns")]
fn mdns_error(phase: &'static str, source: mdns_sd::Error) -> CoreError {
    CoreError::Io(crate::error::context::retained_io(
        std::io::ErrorKind::Other,
        phase,
        source,
    ))
}

#[cfg(feature = "mdns")]
#[path = "discovery_auth.rs"]
pub(crate) mod auth;

#[cfg(feature = "mdns")]
struct BonjourBrowseGuard {
    daemon: mdns_sd::ServiceDaemon,
    service_type: &'static str,
}

#[cfg(feature = "mdns")]
impl Drop for BonjourBrowseGuard {
    fn drop(&mut self) {
        // A browse can be cancelled by dropping its future/stream. Close the
        // background daemon in that path too, not only on the timeout path.
        let _ = self.daemon.stop_browse(self.service_type);
        let _ = self.daemon.shutdown();
    }
}

/// Summary info about a connected iOS device.
#[derive(Clone, serde::Serialize)]
pub struct DeviceInfo {
    pub udid: String,
    pub device_id: u32,
    pub connection_type: String,
    pub product_id: u16,
}

impl std::fmt::Debug for DeviceInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let connection_type = match self.connection_type.as_str() {
            "USB" => "USB",
            "Network" => "Network",
            _ => "Other",
        };
        f.debug_struct("DeviceInfo")
            .field("udid", &crate::redaction::diagnostic_id(&self.udid))
            .field("device_id", &self.device_id)
            .field("connection_type", &connection_type)
            .field("product_id", &self.product_id)
            .finish()
    }
}

impl DeviceInfo {
    pub(crate) fn from_mux(d: crate::mux::MuxDevice) -> Self {
        Self {
            udid: d.serial_number,
            device_id: d.device_id,
            connection_type: d.connection_type,
            product_id: d.product_id,
        }
    }
}

/// A device plug/unplug event.
#[derive(Clone)]
pub enum DeviceEvent {
    Attached(DeviceInfo),
    Detached { udid: String, device_id: u32 },
}

impl std::fmt::Debug for DeviceEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Attached(device) => f.debug_tuple("Attached").field(device).finish(),
            Self::Detached { udid, device_id } => f
                .debug_struct("Detached")
                .field("udid", &crate::redaction::diagnostic_id(udid))
                .field("device_id", device_id)
                .finish(),
        }
    }
}

/// List all currently connected devices via usbmuxd.
pub async fn list_devices() -> Result<Vec<DeviceInfo>, CoreError> {
    let mut mux = MuxClient::connect().await?;
    let devices = mux.list_devices().await?;
    Ok(devices.into_iter().map(DeviceInfo::from_mux).collect())
}

/// Watch for device events using a dedicated usbmuxd Listen connection.
pub async fn watch_devices() -> Result<impl Stream<Item = Result<DeviceEvent, CoreError>>, CoreError>
{
    use tokio_stream::StreamExt;

    let events = crate::mux::listener::listen_events().await?;
    let attached_devices = list_devices().await?;

    Ok(async_stream::stream! {
        let mut mapper = DeviceEventMapper::with_attached_devices(attached_devices);
        tokio::pin!(events);

        while let Some(event) = events.next().await {
            match event {
                Ok(event) => {
                    if let Some(mapped) = mapper.map(event) {
                        yield Ok(mapped);
                    }
                }
                Err(err) => yield Err(CoreError::from(err)),
            }
        }
    })
}

/// Discover iOS 17+ devices via mDNS (for wireless / USB-Ethernet connections).
///
/// Looks for `_remoted._tcp` services, which are advertised by iOS 17+ devices
/// on their USB-Ethernet (or Wi-Fi) interfaces.
///
/// Returns a stream of `(ipv6_address, rsd_port)` pairs for discovered devices.
/// The caller should perform an RSD handshake to get the full service list.
#[cfg(feature = "mdns")]
pub async fn discover_mdns() -> Result<impl Stream<Item = MdnsDevice>, CoreError> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};

    let mdns = ServiceDaemon::new().map_err(|error| mdns_error("create mDNS daemon", error))?;

    let service_type = "_remoted._tcp.local.";
    let guard = BonjourBrowseGuard {
        daemon: mdns,
        service_type,
    };
    let receiver = guard
        .daemon
        .browse(service_type)
        .map_err(|error| mdns_error("start mDNS browse", error))?;

    // Convert mdns_sd sync channel to async stream
    let stream = async_stream::stream! {
        let _guard = guard;
        loop {
            match receiver.recv_async().await {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    // Extract IPv6 addresses
                    for addr in info.get_addresses() {
                        if let std::net::IpAddr::V6(v6) = addr {
                            let port = info.get_port();
                            let props = info.get_properties();
                            let udid = props.get("UniqueDeviceID")
                                .map(|v| v.val_str().to_string())
                                .unwrap_or_default();
                            yield MdnsDevice {
                                ipv6:     *v6,
                                rsd_port: port,
                                udid,
                                name:     info.get_fullname().to_string(),
                            };
                        }
                    }
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    };

    Ok(stream)
}

#[derive(Clone, PartialEq, Eq)]
#[cfg(feature = "mdns")]
pub struct BonjourService {
    pub instance: String,
    pub port: u16,
    pub addresses: Vec<String>,
    pub properties: HashMap<String, String>,
}

#[cfg(feature = "mdns")]
impl std::fmt::Debug for BonjourService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BonjourService")
            .field("instance", &crate::redaction::diagnostic_id(&self.instance))
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "mdns")]
pub const REMOTEPAIRING_MANUAL_PAIRING_SERVICE: &str = "_remotepairing-manual-pairing._tcp.local.";

#[cfg(feature = "mdns")]
pub async fn browse_mobdev2(timeout: Duration) -> Result<Vec<BonjourService>, CoreError> {
    browse_bonjour_service("_apple-mobdev2._tcp.local.", timeout).await
}

#[cfg(feature = "mdns")]
pub async fn browse_remotepairing(timeout: Duration) -> Result<Vec<BonjourService>, CoreError> {
    browse_bonjour_service("_remotepairing._tcp.local.", timeout).await
}

/// Browse `_remotepairing-manual-pairing._tcp.local.` (Apple TV / Vision Pro manual
/// pairing), deduplicate by identifier, and order routable IP addresses before link-local.
#[cfg(feature = "mdns")]
pub async fn browse_remotepairing_manual(
    timeout: Duration,
) -> Result<Vec<BonjourService>, CoreError> {
    let services = browse_bonjour_service(REMOTEPAIRING_MANUAL_PAIRING_SERVICE, timeout).await?;
    Ok(dedupe_and_sort_manual_pairing_services(services))
}

#[cfg(feature = "mdns")]
fn manual_pairing_identifier(service: &BonjourService) -> &str {
    service
        .properties
        .get("identifier")
        .or_else(|| service.properties.get("UniqueDeviceID"))
        .map(String::as_str)
        .filter(|id| !id.trim().is_empty())
        .unwrap_or(service.instance.as_str())
}

#[cfg(feature = "mdns")]
fn is_link_local_ipv6_str(addr: &str) -> bool {
    let lower = addr.to_ascii_lowercase();
    if lower.starts_with("fe80:") {
        return true;
    }
    let ip_part = addr.split('%').next().unwrap_or(addr);
    if let Ok(v6) = ip_part.parse::<std::net::Ipv6Addr>() {
        let seg0 = v6.segments()[0];
        return (seg0 & 0xffc0) == 0xfe80;
    }
    false
}

#[cfg(feature = "mdns")]
fn manual_pairing_address_priority(addr: &str) -> u8 {
    if let Ok(v4) = addr.parse::<std::net::Ipv4Addr>() {
        return if v4.is_link_local() { 2 } else { 0 };
    }
    if addr.contains('%') || is_link_local_ipv6_str(addr) {
        return 3;
    }
    if addr.parse::<std::net::Ipv6Addr>().is_ok() {
        return 1;
    }
    4
}

/// Deduplicate manual-pairing Bonjour services by identifier and sort each
/// service's addresses so routable IPs precede link-local `fe80::` entries.
#[cfg(feature = "mdns")]
pub fn dedupe_and_sort_manual_pairing_services(
    services: Vec<BonjourService>,
) -> Vec<BonjourService> {
    let mut by_id = HashMap::<String, BonjourService>::new();
    for mut service in services {
        let key = manual_pairing_identifier(&service).to_string();
        if let Some(existing) = by_id.get_mut(&key) {
            for addr in service.addresses.drain(..) {
                if existing.addresses.len() < 16 && !existing.addresses.contains(&addr) {
                    existing.addresses.push(addr);
                }
            }
            if service.port != 0 {
                existing.port = service.port;
            }
            for (k, v) in service.properties {
                existing.properties.entry(k).or_insert(v);
            }
        } else {
            by_id.insert(key, service);
        }
    }

    let mut deduped: Vec<BonjourService> = by_id
        .into_values()
        .map(|mut service| {
            let mut seen = std::collections::HashSet::new();
            service.addresses.retain(|addr| seen.insert(addr.clone()));
            service
                .addresses
                .sort_by_key(|addr| (manual_pairing_address_priority(addr), addr.clone()));
            service
        })
        .collect();
    deduped.sort_by(|a, b| {
        manual_pairing_identifier(a)
            .cmp(manual_pairing_identifier(b))
            .then_with(|| a.instance.cmp(&b.instance))
    });
    deduped
}

pub fn mobdev2_wifi_mac(instance: &str) -> Option<&str> {
    let (mac, _) = instance.split_once('@')?;
    if mac.len() != 17
        || !mac
            .split(':')
            .all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(mac)
}

/// A device discovered via mDNS.
#[derive(Clone)]
#[cfg(feature = "mdns")]
pub struct MdnsDevice {
    /// Device's IPv6 address (USB-Ethernet or Wi-Fi)
    pub ipv6: std::net::Ipv6Addr,
    /// RSD port (typically 58783)
    pub rsd_port: u16,
    /// UDID from mDNS TXT record (may be empty)
    pub udid: String,
    /// mDNS service full name
    pub name: String,
}

#[cfg(feature = "mdns")]
impl std::fmt::Debug for MdnsDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdnsDevice")
            .field("udid", &crate::redaction::diagnostic_id(&self.udid))
            .field("rsd_port", &self.rsd_port)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "mdns")]
async fn browse_bonjour_service(
    service_type: &'static str,
    timeout: Duration,
) -> Result<Vec<BonjourService>, CoreError> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};

    let mdns = ServiceDaemon::new().map_err(|error| mdns_error("create mDNS daemon", error))?;
    let guard = BonjourBrowseGuard {
        daemon: mdns,
        service_type,
    };
    let receiver = guard
        .daemon
        .browse(service_type)
        .map_err(|error| mdns_error("start mDNS browse", error))?;

    let deadline = Instant::now() + timeout;
    let mut services = HashMap::<String, BonjourService>::new();

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }

        match tokio::time::timeout(remaining, receiver.recv_async()).await {
            Ok(Ok(ServiceEvent::ServiceResolved(info))) => {
                let instance = info.get_fullname().to_string();
                if services.len() >= 256 && !services.contains_key(&instance) {
                    continue;
                }
                let entry = services
                    .entry(instance.clone())
                    .or_insert_with(|| BonjourService {
                        instance,
                        port: info.get_port(),
                        addresses: Vec::new(),
                        properties: info
                            .get_properties()
                            .iter()
                            .map(|property| {
                                (property.key().to_string(), property.val_str().to_string())
                            })
                            .collect(),
                    });

                entry.port = info.get_port();
                // TXT identifiers and auth tags rotate. Keep them from the
                // same resolution event instead of retaining stale credentials.
                entry.properties = info
                    .get_properties()
                    .iter()
                    .take(64)
                    .map(|property| (property.key().to_string(), property.val_str().to_string()))
                    .collect();
                for address in info.get_addresses() {
                    let full = address.to_string();
                    if entry.addresses.len() < 16 && !entry.addresses.contains(&full) {
                        entry.addresses.push(full);
                    }
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }

    let mut services: Vec<_> = services.into_values().collect();
    services.sort_by(|a, b| a.instance.cmp(&b.instance));
    Ok(services)
}

#[derive(Default)]
struct DeviceEventMapper {
    attached_devices: HashMap<u32, DeviceInfo>,
}

impl DeviceEventMapper {
    fn with_attached_devices(attached_devices: Vec<DeviceInfo>) -> Self {
        let attached_devices = attached_devices
            .into_iter()
            .map(|device| (device.device_id, device))
            .collect();
        Self { attached_devices }
    }

    fn map(&mut self, event: crate::mux::MuxEvent) -> Option<DeviceEvent> {
        match event {
            crate::mux::MuxEvent::Attached(device) => {
                let info = DeviceInfo::from_mux(device);
                self.attached_devices.insert(info.device_id, info.clone());
                Some(DeviceEvent::Attached(info))
            }
            crate::mux::MuxEvent::Detached { device_id } => {
                let udid = self
                    .attached_devices
                    .remove(&device_id)
                    .map(|device| device.udid)
                    .unwrap_or_default();
                Some(DeviceEvent::Detached { udid, device_id })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "mdns")]
    #[test]
    fn connection_native_mdns_keeps_opaque_backend_object_without_guessing_io() {
        use std::error::Error;
        for source in [
            mdns_sd::Error::Again,
            mdns_sd::Error::Msg("owned-private-mdns".into()),
            mdns_sd::Error::ParseIpAddr("owned-private-mdns".into()),
        ] {
            // Backend objects exercise the exact four callers' shared adapter;
            // no real multicast daemon or OS failure is manufactured here.
            let expected = source.clone();
            let error = super::mdns_error("create mDNS daemon", source);
            assert_eq!(error.class(), crate::ErrorClass::Unknown);
            let crate::CoreError::Io(io) = &error else {
                panic!("backend lost")
            };
            assert_eq!(io.kind(), std::io::ErrorKind::Other);
            assert_eq!(
                io.source().unwrap().downcast_ref::<mdns_sd::Error>(),
                Some(&expected)
            );
            assert!(!format!("{error:?} {:?}", io.get_ref()).contains("owned-private"));
        }
    }

    use super::*;

    #[test]
    fn discovery_debug_redacts_identifiers_but_device_selection_keeps_raw_fields() {
        let secret = "synthetic-discovery-private-identifier";
        let device = DeviceInfo {
            udid: secret.into(),
            device_id: 7,
            connection_type: secret.into(),
            product_id: 1,
        };
        let attached = DeviceEvent::Attached(device.clone());
        let detached = DeviceEvent::Detached {
            udid: secret.into(),
            device_id: 7,
        };
        let mux = crate::mux::MuxDevice {
            serial_number: secret.into(),
            device_id: 7,
            connection_type: secret.into(),
            product_id: 1,
        };
        let output = format!("{device:?} {device:#?} {attached:?} {attached:#?} {detached:?} {detached:#?} {mux:?} {mux:#?}");
        assert!(!output.contains(secret));
        assert!(output.contains("id:"));
        assert_eq!(device.udid, secret);
        assert_eq!(serde_json::to_value(&device).unwrap()["udid"], secret);
    }

    #[cfg(feature = "mdns")]
    #[test]
    fn bonjour_debug_omits_txt_data_names_and_addresses() {
        let secret = "synthetic-bonjour-private-data";
        let service = BonjourService {
            instance: secret.into(),
            port: 1234,
            addresses: vec![secret.into()],
            properties: HashMap::from([(secret.into(), secret.into())]),
        };
        let device = MdnsDevice {
            ipv6: "2001:db8::1234".parse().unwrap(),
            rsd_port: 1234,
            udid: secret.into(),
            name: secret.into(),
        };
        let output = format!("{service:?} {service:#?} {device:?} {device:#?}");
        assert!(!output.contains(secret));
        assert!(!output.contains("2001:db8::1234"));
        assert!(output.contains("1234"));
        assert_eq!(service.properties[secret], secret);
    }

    #[test]
    fn mapper_preserves_attached_device_details() {
        let mut mapper = DeviceEventMapper::default();
        let event = mapper
            .map(crate::mux::MuxEvent::Attached(crate::mux::MuxDevice {
                device_id: 2,
                serial_number: "00008150-000A584C0E62401C".into(),
                connection_type: "USB".into(),
                product_id: 0,
            }))
            .expect("attached event should map");

        match event {
            DeviceEvent::Attached(device) => {
                assert_eq!(device.udid, "00008150-000A584C0E62401C");
                assert_eq!(device.device_id, 2);
                assert_eq!(device.connection_type, "USB");
                assert_eq!(device.product_id, 0);
            }
            DeviceEvent::Detached { .. } => panic!("expected attached event"),
        }
    }

    #[test]
    fn mapper_rehydrates_udid_for_detached_device() {
        let mut mapper = DeviceEventMapper::default();
        mapper.map(crate::mux::MuxEvent::Attached(crate::mux::MuxDevice {
            device_id: 7,
            serial_number: "detaching-udid".into(),
            connection_type: "USB".into(),
            product_id: 0,
        }));

        let event = mapper
            .map(crate::mux::MuxEvent::Detached { device_id: 7 })
            .expect("detached event should map");

        assert!(matches!(
            event,
            DeviceEvent::Detached {
                udid,
                device_id: 7
            } if udid == "detaching-udid"
        ));
    }

    #[test]
    fn mapper_emits_empty_udid_when_detach_arrives_without_prior_attach() {
        let mut mapper = DeviceEventMapper::default();
        let event = mapper
            .map(crate::mux::MuxEvent::Detached { device_id: 99 })
            .expect("detached event should still map");

        assert!(matches!(
            event,
            DeviceEvent::Detached {
                udid,
                device_id: 99
            } if udid.is_empty()
        ));
    }

    #[test]
    fn mapper_uses_seeded_devices_for_initial_detach_events() {
        let mut mapper = DeviceEventMapper::with_attached_devices(vec![DeviceInfo {
            udid: "seeded-udid".into(),
            device_id: 42,
            connection_type: "USB".into(),
            product_id: 0,
        }]);

        let event = mapper
            .map(crate::mux::MuxEvent::Detached { device_id: 42 })
            .expect("detached event should still map");

        assert!(matches!(
            event,
            DeviceEvent::Detached {
                udid,
                device_id: 42
            } if udid == "seeded-udid"
        ));
    }

    #[test]
    fn extracts_wifi_mac_from_mobdev2_instance() {
        let mac = mobdev2_wifi_mac(
            "34:10:be:1b:a6:4c@fe80::3610:beff:fe1b:a64c-supportsRP-24._apple-mobdev2._tcp.local.",
        )
        .expect("mobdev2 instance should contain Wi-Fi MAC");

        assert_eq!(mac, "34:10:be:1b:a6:4c");
    }

    #[test]
    fn rejects_non_mobdev2_instance_without_wifi_mac() {
        assert!(mobdev2_wifi_mac("_apple-mobdev2._tcp.local.").is_none());
    }

    #[cfg(feature = "mdns")]
    #[test]
    fn manual_pairing_dedupes_by_identifier_and_sorts_routable_before_link_local() {
        let services = vec![
            BonjourService {
                instance: "DeviceA._remotepairing-manual-pairing._tcp.local.".into(),
                port: 49152,
                addresses: vec!["fe80::1%en0".into(), "169.254.1.2".into(), "fd00::5".into()],
                properties: HashMap::from([
                    ("identifier".into(), "ID-1".into()),
                    ("name".into(), "Living Room Apple TV".into()),
                ]),
            },
            BonjourService {
                instance: "DeviceA-dup._remotepairing-manual-pairing._tcp.local.".into(),
                port: 49153,
                addresses: vec![
                    "fe80::1%en0".into(),
                    "192.168.1.42".into(),
                    "fe80::2".into(),
                ],
                properties: HashMap::from([("identifier".into(), "ID-1".into())]),
            },
            BonjourService {
                instance: "DeviceB._remotepairing-manual-pairing._tcp.local.".into(),
                port: 49152,
                addresses: vec!["fe80::9".into(), "2001:db8::9".into()],
                properties: HashMap::from([("identifier".into(), "ID-2".into())]),
            },
        ];

        let out = dedupe_and_sort_manual_pairing_services(services);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].properties.get("identifier").map(String::as_str),
            Some("ID-1")
        );
        assert_eq!(out[0].port, 49153);
        assert_eq!(
            out[0].addresses,
            vec![
                "192.168.1.42",
                "fd00::5",
                "169.254.1.2",
                "fe80::1%en0",
                "fe80::2",
            ]
        );
        assert_eq!(
            out[0].properties.get("name").map(String::as_str),
            Some("Living Room Apple TV")
        );
        assert_eq!(
            out[1].properties.get("identifier").map(String::as_str),
            Some("ID-2")
        );
        assert_eq!(out[1].addresses, vec!["2001:db8::9", "fe80::9"]);
    }
}
