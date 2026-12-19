//! Public connection entry points and strategy selection.

use super::activation_policy::{ActivationPolicy, Immediate};
use super::lockdown_transport::{
    connect_via_lockdown_transport, load_pair_record, require_pair_record, try_load_pair_record,
};
#[cfg(feature = "tunnel")]
use super::tunnel_connect::connect_via_remote_pairing_target;
#[cfg(all(feature = "tunnel", feature = "mdns"))]
use super::tunnel_connect::{
    connect_via_direct_rsd_target, discover_direct_rsd_targets, discover_remote_pairing_targets,
};
use super::{
    ConnectOptions, ConnectedDevice, InitialRsdProbe, InitialRsdProbeSkipReason, LockdownTransport,
    TunnelOwner,
};
use crate::discovery::DeviceInfo;
use crate::error::CoreError;
use crate::mux::MuxClient;
#[cfg(feature = "tunnel")]
use std::time::Duration;

const DEFAULT_REMOTE_PAIRING_PORT: u16 = 49152;
const MOBDEV2_UNENCRYPTED_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MOBDEV2_RECORD_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const MOBDEV2_PROBE_TOTAL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(12);
const MOBDEV2_MAX_PROBE_RECORDS: usize = 128;
const MOBDEV2_MAX_PROBE_ATTEMPTS: usize = 32;

pub async fn connect(udid: &str, opts: ConnectOptions) -> Result<ConnectedDevice, CoreError> {
    Box::pin(connect_with_mobdev2_fallback(udid, opts, None)).await
}

/// Connect with caller cleanup ownership established before native activation
/// and the initial RSD probe. Each strategy attempt reserves separately.
pub async fn connect_with_owner(
    udid: &str,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
) -> Result<ConnectedDevice, CoreError> {
    Box::pin(connect_with_mobdev2_fallback(udid, opts, Some(owner))).await
}

async fn connect_with_mobdev2_fallback(
    udid: &str,
    opts: ConnectOptions,
    owner: Option<&dyn TunnelOwner>,
) -> Result<ConnectedDevice, CoreError> {
    match connect_inner(udid, opts.clone(), owner, None, Immediate).await {
        Ok(device) => Ok(device),
        Err(CoreError::DeviceNotFound(missing_udid)) => {
            #[cfg(feature = "mdns")]
            if let Ok(paired) = super::discovery_match::discover_paired_mobdev2_devices().await {
                if let Some(target) = paired.into_iter().find(|target| target.udid == udid) {
                    return connect_tcp_lockdown_tunnel_inner(
                        udid,
                        &target.host,
                        opts,
                        owner,
                        None,
                        Immediate,
                    )
                    .await;
                }
            }
            Err(CoreError::DeviceNotFound(missing_udid))
        }
        Err(err) => Err(err),
    }
}

async fn connect_inner<P: ActivationPolicy>(
    udid: &str,
    opts: ConnectOptions,
    owner: Option<&dyn TunnelOwner>,
    initial_rsd_bank: Option<&std::sync::Arc<tokio::sync::Semaphore>>,
    policy: P,
) -> Result<P::Output, CoreError> {
    let mut mux = MuxClient::connect().await?;
    let devices = mux.list_devices().await?;
    let dev = select_mux_device(devices, udid)
        .ok_or_else(|| CoreError::DeviceNotFound(udid.to_string()))?;

    let info = DeviceInfo {
        udid: dev.serial_number.clone(),
        device_id: dev.device_id,
        connection_type: dev.connection_type.clone(),
        product_id: dev.product_id,
    };

    let pair_record = load_pair_record(udid, opts.pair_record_path.as_deref())?;
    connect_via_lockdown_transport(
        info,
        pair_record,
        LockdownTransport::Usbmux {
            device_id: dev.device_id,
        },
        opts,
        super::tunnel_owner::InitialOwner::new(owner, initial_rsd_bank).with_policy(policy),
    )
    .await
}

pub async fn connect_direct_usb_tunnel(
    udid: &str,
    rsd_ip: Option<&str>,
    opts: ConnectOptions,
) -> Result<ConnectedDevice, CoreError> {
    connect_direct_usb_tunnel_inner(udid, rsd_ip, opts, None, None, Immediate).await
}

/// Direct USB connection with per-target caller cleanup reservations.
pub async fn connect_direct_usb_tunnel_with_owner(
    udid: &str,
    rsd_ip: Option<&str>,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
) -> Result<ConnectedDevice, CoreError> {
    connect_direct_usb_tunnel_inner(udid, rsd_ip, opts, Some(owner), None, Immediate).await
}

async fn connect_direct_usb_tunnel_inner<P: ActivationPolicy>(
    udid: &str,
    rsd_ip: Option<&str>,
    opts: ConnectOptions,
    owner: Option<&dyn TunnelOwner>,
    initial_rsd_bank: Option<&std::sync::Arc<tokio::sync::Semaphore>>,
    policy: P,
) -> Result<P::Output, CoreError> {
    let mut mux = MuxClient::connect().await?;
    let devices = mux.list_devices().await?;
    let dev = select_mux_device(devices, udid)
        .ok_or_else(|| CoreError::DeviceNotFound(udid.to_string()))?;
    let pair_record = try_load_pair_record(udid, opts.pair_record_path.as_deref());
    let info = DeviceInfo {
        udid: dev.serial_number.clone(),
        device_id: dev.device_id,
        connection_type: dev.connection_type.clone(),
        product_id: dev.product_id,
    };
    let lockdown_transport = LockdownTransport::Usbmux {
        device_id: dev.device_id,
    };

    if opts.skip_tunnel {
        let pair_record =
            require_pair_record(pair_record, udid, "direct USB lockdown access requires")?;
        return policy.without_tunnel(ConnectedDevice {
            info,
            tunnel: None,
            rsd: None,
            #[cfg(feature = "tunnel")]
            owned_initial_rsd: None,
            #[cfg(feature = "tunnel")]
            owned_initial_bank: None,
            #[cfg(feature = "tunnel")]
            prepared_rsd: None,
            #[cfg(feature = "tunnel")]
            owned_prepared_rsd: None,
            initial_rsd_probe: InitialRsdProbe::skipped(InitialRsdProbeSkipReason::TunnelSkipped),
            pair_record: Some(pair_record),
            lockdown_transport,
        });
    }

    #[cfg(not(all(feature = "tunnel", feature = "mdns")))]
    {
        let _ = (rsd_ip, owner, initial_rsd_bank);
        Err(CoreError::Unsupported(
            "direct USB tunnel support requires ios-core features 'tunnel' and 'mdns'".into(),
        ))
    }

    #[cfg(all(feature = "tunnel", feature = "mdns"))]
    {
        let targets = discover_direct_rsd_targets(udid, rsd_ip).await?;
        if targets.is_empty() {
            return Err(CoreError::Unsupported(format!(
                "no _remoted target matched device {}",
                crate::redaction::diagnostic_id(udid)
            )));
        }

        let mut last_error = None;
        for target in targets {
            match connect_via_direct_rsd_target(
                info.clone(),
                pair_record.clone(),
                lockdown_transport.clone(),
                opts.clone(),
                target,
                super::tunnel_owner::InitialOwner::new(owner, initial_rsd_bank).with_policy(policy),
            )
            .await
            {
                Ok(device) => return Ok(device),
                Err(err) => last_error = Some(err),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            CoreError::Unsupported(format!(
                "no direct RSD target produced a tunnel for device {}",
                crate::redaction::diagnostic_id(udid)
            ))
        }))
    }
}

/// Connect only to Bonjour advertisements recognized by existing RemotePairing
/// trust records. An empty identifier selects a single matched device; several
/// devices require an explicit identifier or host filter. Legacy records without
/// a peer altIRK remain usable through direct RSD, but cannot identify Wi-Fi adverts.
pub async fn connect_remote_pairing_tunnel(
    udid: &str,
    host: Option<&str>,
    opts: ConnectOptions,
) -> Result<ConnectedDevice, CoreError> {
    connect_remote_pairing_tunnel_inner(udid, host, opts, None, None, Immediate).await
}

/// Existing-trust RemotePairing connection with per-target cleanup ownership.
/// A target timing out after activation retains its owner for caller cleanup;
/// a subsequent target must acquire a new reservation before transport work.
pub async fn connect_remote_pairing_tunnel_with_owner(
    udid: &str,
    host: Option<&str>,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
) -> Result<ConnectedDevice, CoreError> {
    connect_remote_pairing_tunnel_inner(udid, host, opts, Some(owner), None, Immediate).await
}

async fn connect_remote_pairing_tunnel_inner<P: ActivationPolicy>(
    udid: &str,
    host: Option<&str>,
    opts: ConnectOptions,
    owner: Option<&dyn TunnelOwner>,
    initial_rsd_bank: Option<&std::sync::Arc<tokio::sync::Semaphore>>,
    policy: P,
) -> Result<P::Output, CoreError> {
    let pair_record = try_load_pair_record(udid, opts.pair_record_path.as_deref());
    let info = DeviceInfo {
        udid: udid.to_string(),
        device_id: 0,
        connection_type: "Network".into(),
        product_id: 0,
    };

    if opts.skip_tunnel {
        let pair_record =
            require_pair_record(pair_record, udid, "remote pairing lockdown access requires")?;
        return policy.without_tunnel(ConnectedDevice {
            info,
            tunnel: None,
            rsd: None,
            #[cfg(feature = "tunnel")]
            owned_initial_rsd: None,
            #[cfg(feature = "tunnel")]
            owned_initial_bank: None,
            #[cfg(feature = "tunnel")]
            prepared_rsd: None,
            #[cfg(feature = "tunnel")]
            owned_prepared_rsd: None,
            initial_rsd_probe: InitialRsdProbe::skipped(InitialRsdProbeSkipReason::TunnelSkipped),
            pair_record: Some(pair_record),
            lockdown_transport: LockdownTransport::Tcp {
                host: host.unwrap_or_default().to_string(),
            },
        });
    }

    #[cfg(not(all(feature = "tunnel", feature = "mdns")))]
    {
        let _ = (host, owner, initial_rsd_bank);
        Err(CoreError::Unsupported(
            "remote pairing tunnel support requires ios-core features 'tunnel' and 'mdns'".into(),
        ))
    }

    #[cfg(all(feature = "tunnel", feature = "mdns"))]
    {
        let targets = discover_remote_pairing_targets(udid, host).await?;
        if targets.is_empty() {
            return Err(CoreError::Unsupported(
                "no RemotePairing target matched the requested device and host".into(),
            ));
        }

        let mut last_error = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        for (remote_identifier, remote_host, port) in targets {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let mut remote_info = info.clone();
            remote_info.udid = remote_identifier.clone();
            let candidate_pair_record = if udid.is_empty() {
                try_load_pair_record(&remote_identifier, opts.pair_record_path.as_deref())
            } else {
                pair_record.clone()
            };
            match tokio::time::timeout_at(
                (tokio::time::Instant::now() + Duration::from_secs(10)).min(deadline),
                connect_via_remote_pairing_target(
                    remote_info,
                    candidate_pair_record,
                    opts.clone(),
                    &remote_identifier,
                    &remote_host,
                    port,
                    super::tunnel_owner::InitialOwner::new(owner, initial_rsd_bank)
                        .with_policy(policy),
                ),
            )
            .await
            {
                Ok(Ok(device)) => return Ok(device),
                Ok(Err(err)) => last_error = Some(err),
                Err(_) => {
                    last_error = Some(CoreError::Protocol(
                        "remote pairing connection timed out".into(),
                    ))
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            CoreError::Unsupported(
                "no remote pairing target produced a tunnel for the requested device".into(),
            )
        }))
    }
}

pub async fn connect_tcp_lockdown_tunnel(
    udid: &str,
    host: &str,
    opts: ConnectOptions,
) -> Result<ConnectedDevice, CoreError> {
    connect_tcp_lockdown_tunnel_inner(udid, host, opts, None, None, Immediate).await
}

/// Connect directly to a RemotePairing TCP endpoint (`host` or `host:port`,
/// defaulting to port 49152) without relying on mDNS discovery.
///
/// Accepts IPv4, bare IPv6, `[ipv6]`, `[ipv6]:port`, `host:port`, and `host`.
/// When `udid` is empty, the device identifier is read from the handshake
/// `peerDeviceInfo.identifier` before loading RemotePairing credentials.
pub async fn connect_remote_pairing_host(
    udid: &str,
    host_and_optional_port: &str,
    opts: ConnectOptions,
) -> Result<ConnectedDevice, CoreError> {
    let (host, port) =
        parse_host_and_optional_port(host_and_optional_port, DEFAULT_REMOTE_PAIRING_PORT)?;
    let pair_record = if udid.is_empty() {
        None
    } else {
        try_load_pair_record(udid, opts.pair_record_path.as_deref())
    };
    let info = DeviceInfo {
        udid: udid.to_string(),
        device_id: 0,
        connection_type: "Network".into(),
        product_id: 0,
    };

    if opts.skip_tunnel {
        let pair_record =
            require_pair_record(pair_record, udid, "remote pairing lockdown access requires")?;
        return Ok(ConnectedDevice {
            info,
            tunnel: None,
            rsd: None,
            #[cfg(feature = "tunnel")]
            owned_initial_rsd: None,
            #[cfg(feature = "tunnel")]
            owned_initial_bank: None,
            #[cfg(feature = "tunnel")]
            prepared_rsd: None,
            #[cfg(feature = "tunnel")]
            owned_prepared_rsd: None,
            initial_rsd_probe: InitialRsdProbe::skipped(InitialRsdProbeSkipReason::TunnelSkipped),
            pair_record: Some(pair_record),
            lockdown_transport: LockdownTransport::Tcp { host },
        });
    }

    #[cfg(not(feature = "tunnel"))]
    {
        let _ = (port, info, pair_record);
        Err(CoreError::Unsupported(
            "remote pairing host connection requires ios-core feature 'tunnel'".into(),
        ))
    }

    #[cfg(feature = "tunnel")]
    {
        let device = tokio::time::timeout(
            Duration::from_secs(30),
            connect_via_remote_pairing_target(
                info,
                pair_record,
                opts,
                udid,
                &host,
                port,
                super::tunnel_owner::InitialOwner::new(None, None).with_policy(Immediate),
            ),
        )
        .await
        .map_err(|_| CoreError::Protocol("remote pairing host connection timed out".into()))??;
        Ok(device)
    }
}

/// Connect directly to a network lockdown (`mobdev2`) host on port 62078.
///
/// When `udid` is `None` (or empty), this first tries an unencrypted lockdown
/// `GetValue(UniqueDeviceID)` query and then safely probes known local pair
/// records (bounded by attempt count and deadline).
pub async fn connect_mobdev2_host(
    udid: Option<&str>,
    host: &str,
    opts: ConnectOptions,
) -> Result<ConnectedDevice, CoreError> {
    let (parsed_host, port) = parse_host_and_optional_port(host, crate::lockdown::LOCKDOWN_PORT)?;
    if port != crate::lockdown::LOCKDOWN_PORT {
        return Err(CoreError::Unsupported(format!(
            "mobdev2 host connections require lockdown port {}, got {port}",
            crate::lockdown::LOCKDOWN_PORT
        )));
    }

    if let Some(udid) = udid.filter(|u| !u.is_empty()) {
        return connect_tcp_lockdown_tunnel_inner(udid, &parsed_host, opts, None, None, Immediate)
            .await;
    }

    // Try unencrypted UniqueDeviceID query first when available.
    if let Ok(Some(queried_udid)) = probe_mobdev2_unencrypted_udid(&parsed_host, port).await {
        if let Some(pair_record) =
            try_load_pair_record(&queried_udid, opts.pair_record_path.as_deref())
        {
            let info = DeviceInfo {
                udid: queried_udid,
                device_id: 0,
                connection_type: "Network".into(),
                product_id: 0,
            };
            return connect_via_lockdown_transport(
                info,
                pair_record,
                LockdownTransport::Tcp { host: parsed_host },
                opts,
                super::tunnel_owner::InitialOwner::new(None, None).with_policy(Immediate),
            )
            .await;
        }
    }

    // Fall back to bounded probing of known pair records.
    let explicit_path = opts.pair_record_path.clone();
    let candidates =
        tokio::task::spawn_blocking(move || load_mobdev2_candidates(explicit_path.as_deref()))
            .await
            .map_err(|error| {
                crate::error::context::retained_io(
                    std::io::ErrorKind::Other,
                    "load mobdev2 pair records",
                    error,
                )
            })?;
    if candidates.is_empty() {
        return Err(CoreError::Unsupported(
            "no local lockdown pair records available to match mobdev2 host".into(),
        ));
    }

    let deadline = tokio::time::Instant::now() + MOBDEV2_PROBE_TOTAL_DEADLINE;
    for (hint_udid, record) in candidates.into_iter().take(MOBDEV2_MAX_PROBE_ATTEMPTS) {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let attempt_deadline =
            (tokio::time::Instant::now() + MOBDEV2_RECORD_PROBE_TIMEOUT).min(deadline);
        match tokio::time::timeout_at(
            attempt_deadline,
            probe_mobdev2_pair_record(&parsed_host, port, &record),
        )
        .await
        {
            Ok(Ok(Some(resolved_udid))) => {
                let effective_udid = if resolved_udid.is_empty() {
                    hint_udid
                } else {
                    resolved_udid
                };
                let info = DeviceInfo {
                    udid: effective_udid,
                    device_id: 0,
                    connection_type: "Network".into(),
                    product_id: 0,
                };
                return connect_via_lockdown_transport(
                    info,
                    record,
                    LockdownTransport::Tcp { host: parsed_host },
                    opts,
                    super::tunnel_owner::InitialOwner::new(None, None).with_policy(Immediate),
                )
                .await;
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => continue,
        }
    }

    Err(CoreError::Unsupported(
        "no local lockdown pair record matched the mobdev2 host".into(),
    ))
}

impl ConnectedDevice {
    /// Construct a [`ConnectedDevice`] backed by an already-existing RSD endpoint
    /// without opening a new CoreDevice tunnel.
    ///
    /// Performs the initial RSD handshake directly against `addr:port` so
    /// [`Self::rsd`], [`Self::connect_rsd_service`], and [`Self::connect_xpc_service`]
    /// work against the existing endpoint.
    pub async fn connect_direct_rsd(addr: std::net::IpAddr, port: u16) -> Result<Self, CoreError> {
        if port == 0 {
            return Err(CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "direct RSD port must be nonzero",
            )));
        }

        #[cfg(not(feature = "tunnel"))]
        {
            let _ = addr;
            Err(CoreError::Unsupported(
                "direct RSD connection requires ios-core feature 'tunnel'".into(),
            ))
        }

        #[cfg(feature = "tunnel")]
        {
            let sock_addr = std::net::SocketAddr::new(addr, port);
            let rsd = crate::xpc::rsd::handshake_with_connector(|| async {
                let stream = tokio::time::timeout(
                    crate::tunnel::TUNNEL_CONNECT_TIMEOUT,
                    tokio::net::TcpStream::connect(sock_addr),
                )
                .await
                .map_err(|elapsed| {
                    crate::XpcError::Io(crate::error::context::retained_io(
                        std::io::ErrorKind::TimedOut,
                        "direct RSD dial timed out",
                        elapsed,
                    ))
                })?
                .map_err(crate::XpcError::from)?;
                Ok(stream)
            })
            .await
            .map_err(CoreError::Xpc)?;

            let udid = rsd.udid.clone();
            // `TunnelEndpoint::resolve` parses IPv6 addresses; represent IPv4
            // endpoints as IPv4-mapped IPv6 until TunnelEndpoint handles IpAddr.
            let server_address = match addr {
                std::net::IpAddr::V6(v6) => v6.to_string(),
                std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped().to_string(),
            };
            let (handle, _cancel_rx) = crate::tunnel::manager::TunnelHandle::new(
                udid.clone(),
                crate::tunnel::TunnelInfo {
                    server_address,
                    server_rsd_port: port,
                    client_address: String::new(),
                    client_mtu: 0,
                },
                None,
            );
            let (rsd, initial_rsd_probe) =
                super::rsd_observation::RsdProbeOutcome::Completed(Ok(rsd)).into_parts();

            Ok(ConnectedDevice {
                info: DeviceInfo {
                    udid,
                    device_id: 0,
                    connection_type: "RSD".into(),
                    product_id: 0,
                },
                tunnel: Some(std::sync::Arc::new(handle)),
                rsd,
                owned_initial_rsd: None,
                owned_initial_bank: None,
                owned_prepared_rsd: None,
                prepared_rsd: None,
                initial_rsd_probe,
                pair_record: None,
                lockdown_transport: LockdownTransport::Tcp {
                    host: addr.to_string(),
                },
            })
        }
    }
}

/// Parse `host`, `host:port`, `[ipv6]`, `[ipv6]:port`, or bare `ipv6` (with optional `%zone`).
pub(crate) fn parse_host_and_optional_port(
    spec: &str,
    default_port: u16,
) -> Result<(String, u16), CoreError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "host specification cannot be empty",
        )));
    }
    if default_port == 0 {
        return Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "default port must be nonzero",
        )));
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, port_str)) = rest.split_once("]:") {
            validate_ipv6_with_optional_zone(host)?;
            let port = parse_nonzero_port(port_str)?;
            return Ok((host.to_string(), port));
        }
        if let Some(host) = rest.strip_suffix(']') {
            validate_ipv6_with_optional_zone(host)?;
            return Ok((host.to_string(), default_port));
        }
        return Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unterminated IPv6 bracket in host specification",
        )));
    }

    let colon_count = trimmed.bytes().filter(|b| *b == b':').count();
    if colon_count > 1 {
        validate_ipv6_with_optional_zone(trimmed)?;
        return Ok((trimmed.to_string(), default_port));
    }

    if let Some((host, port_str)) = trimmed.split_once(':') {
        let host = host.trim();
        if host.is_empty() {
            return Err(CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "host cannot be empty before port",
            )));
        }
        let port = parse_nonzero_port(port_str)?;
        return Ok((host.to_string(), port));
    }

    Ok((trimmed.to_string(), default_port))
}

fn validate_ipv6_with_optional_zone(host: &str) -> Result<(), CoreError> {
    if host.is_empty() {
        return Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "IPv6 host cannot be empty",
        )));
    }
    let (addr_part, zone_part) = match host.split_once('%') {
        Some((addr, zone)) => (addr, Some(zone)),
        None => (host, None),
    };
    if let Some(zone) = zone_part {
        if zone.is_empty() {
            return Err(CoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "IPv6 zone identifier cannot be empty",
            )));
        }
    }
    addr_part.parse::<std::net::Ipv6Addr>().map_err(|error| {
        CoreError::Io(crate::error::context::retained_io(
            std::io::ErrorKind::InvalidInput,
            "parse IPv6 host address",
            error,
        ))
    })?;
    Ok(())
}

fn parse_nonzero_port(port_str: &str) -> Result<u16, CoreError> {
    let port: u16 = port_str.trim().parse().map_err(|error| {
        CoreError::Io(crate::error::context::retained_io(
            std::io::ErrorKind::InvalidInput,
            "parse port number",
            error,
        ))
    })?;
    if port == 0 {
        return Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "port must be nonzero",
        )));
    }
    Ok(port)
}

async fn probe_mobdev2_unencrypted_udid(
    host: &str,
    port: u16,
) -> Result<Option<String>, CoreError> {
    use crate::lockdown::protocol::{recv_lockdown, send_lockdown, GetValueRequest};
    let result = tokio::time::timeout(MOBDEV2_UNENCRYPTED_PROBE_TIMEOUT, async {
        let mut stream = tokio::net::TcpStream::connect((host, port)).await?;
        send_lockdown(
            &mut stream,
            &GetValueRequest {
                label: "ios-rs",
                request: "GetValue",
                domain: None,
                key: Some("UniqueDeviceID"),
            },
        )
        .await?;
        let response: plist::Value = recv_lockdown(&mut stream).await?;
        let udid = response
            .as_dictionary()
            .and_then(|dict| dict.get("Value"))
            .and_then(plist::Value::as_string)
            .filter(|id| !id.is_empty())
            .map(ToOwned::to_owned);
        Ok::<_, CoreError>(udid)
    })
    .await;
    match result {
        Ok(inner) => inner,
        Err(elapsed) => Err(CoreError::Io(crate::error::context::retained_io(
            std::io::ErrorKind::TimedOut,
            "mobdev2 unencrypted UDID probe timed out",
            elapsed,
        ))),
    }
}

fn load_mobdev2_candidates(
    explicit_path: Option<&std::path::Path>,
) -> Vec<(
    String,
    std::sync::Arc<crate::lockdown::pair_record::PairRecord>,
)> {
    use crate::lockdown::pair_record::{default_pair_record_dir, PairRecord};

    if let Some(path) = explicit_path {
        let hint = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string();
        return PairRecord::load_from_path(path, &hint)
            .ok()
            .map(|record| vec![(hint, std::sync::Arc::new(record))])
            .unwrap_or_default();
    }

    let dir = default_pair_record_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .take(4096)
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "plist"))
        .collect();
    paths.sort();
    paths.truncate(MOBDEV2_MAX_PROBE_RECORDS);
    paths
        .into_iter()
        .filter_map(|path| {
            let udid = path.file_stem()?.to_str()?;
            if udid.starts_with("remote_") || udid == "SystemConfiguration" {
                return None;
            }
            let record = PairRecord::load_from_path(&path, udid).ok()?;
            if record.host_id.is_empty() {
                return None;
            }
            Some((udid.to_string(), std::sync::Arc::new(record)))
        })
        .collect()
}

async fn probe_mobdev2_pair_record(
    host: &str,
    port: u16,
    record: &crate::lockdown::pair_record::PairRecord,
) -> Result<Option<String>, CoreError> {
    use crate::lockdown::protocol::{
        recv_lockdown, send_lockdown, GetValueRequest, GetValueResponse, StopSessionRequest,
    };
    use crate::lockdown::session::start_lockdown_session;

    let stream = tokio::net::TcpStream::connect((host, port)).await?;
    let (session_id, mut reader, mut writer) = start_lockdown_session(stream, record).await?;
    send_lockdown(
        &mut writer,
        &GetValueRequest {
            label: "ios-rs",
            request: "GetValue",
            domain: None,
            key: Some("UniqueDeviceID"),
        },
    )
    .await?;
    let response: GetValueResponse = recv_lockdown(&mut reader).await?;
    let resolved = response
        .value
        .as_string()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let _ = send_lockdown(
        &mut writer,
        &StopSessionRequest {
            label: "ios-rs",
            request: "StopSession",
            session_id,
        },
    )
    .await;
    Ok(resolved)
}

/// TCP lockdown connection with caller ownership before initial RSD probing.
pub async fn connect_tcp_lockdown_tunnel_with_owner(
    udid: &str,
    host: &str,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
) -> Result<ConnectedDevice, CoreError> {
    connect_tcp_lockdown_tunnel_inner(udid, host, opts, Some(owner), None, Immediate).await
}

async fn connect_tcp_lockdown_tunnel_inner<P: ActivationPolicy>(
    udid: &str,
    host: &str,
    opts: ConnectOptions,
    owner: Option<&dyn TunnelOwner>,
    initial_rsd_bank: Option<&std::sync::Arc<tokio::sync::Semaphore>>,
    policy: P,
) -> Result<P::Output, CoreError> {
    let pair_record = load_pair_record(udid, opts.pair_record_path.as_deref())?;
    let info = DeviceInfo {
        udid: udid.to_string(),
        device_id: 0,
        connection_type: "Network".into(),
        product_id: 0,
    };
    connect_via_lockdown_transport(
        info,
        pair_record,
        LockdownTransport::Tcp {
            host: host.to_string(),
        },
        opts,
        super::tunnel_owner::InitialOwner::new(owner, initial_rsd_bank).with_policy(policy),
    )
    .await
}

fn select_mux_device(
    devices: Vec<crate::mux::MuxDevice>,
    udid: &str,
) -> Option<crate::mux::MuxDevice> {
    let mut fallback = None;

    for device in devices {
        if device.serial_number != udid {
            continue;
        }

        let is_usb = device.connection_type.eq_ignore_ascii_case("USB");
        fallback = Some(device);

        if is_usb {
            return fallback;
        }
    }

    fallback
}

/// Connect with an immutable initial RSD directory admitted from the original
/// reservation bank. Cleanup ownership, transport selection and clocks remain
/// those of the owner-aware connection. No mutable legacy device is exported.
#[cfg(feature = "tunnel")]
pub async fn connect_owned_with_owner(
    udid: &str,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<super::OwnedConnectedDevice, CoreError> {
    connect_inner(udid, opts, Some(owner), Some(bank), Immediate)
        .await
        .map(super::OwnedConnectedDevice::new)
}

/// Connect with an immutable initial RSD directory admitted from the original
/// reservation bank. Cleanup ownership, transport selection and clocks remain
/// those of the owner-aware connection. No mutable legacy device is exported.
#[cfg(feature = "tunnel")]
pub async fn connect_direct_usb_tunnel_owned_with_owner(
    udid: &str,
    rsd_ip: Option<&str>,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<super::OwnedConnectedDevice, CoreError> {
    connect_direct_usb_tunnel_inner(udid, rsd_ip, opts, Some(owner), Some(bank), Immediate)
        .await
        .map(super::OwnedConnectedDevice::new)
}

/// Connect with an immutable initial RSD directory admitted from the original
/// reservation bank. Cleanup ownership, transport selection and clocks remain
/// those of the owner-aware connection. No mutable legacy device is exported.
#[cfg(feature = "tunnel")]
pub async fn connect_remote_pairing_tunnel_owned_with_owner(
    udid: &str,
    host: Option<&str>,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<super::OwnedConnectedDevice, CoreError> {
    connect_remote_pairing_tunnel_inner(udid, host, opts, Some(owner), Some(bank), Immediate)
        .await
        .map(super::OwnedConnectedDevice::new)
}

/// Connect with an immutable initial RSD directory admitted from the original
/// reservation bank. Cleanup ownership, transport selection and clocks remain
/// those of the owner-aware connection. No mutable legacy device is exported.
#[cfg(feature = "tunnel")]
pub async fn connect_tcp_lockdown_tunnel_owned_with_owner(
    udid: &str,
    host: &str,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<super::OwnedConnectedDevice, CoreError> {
    connect_tcp_lockdown_tunnel_inner(udid, host, opts, Some(owner), Some(bank), Immediate)
        .await
        .map(super::OwnedConnectedDevice::new)
}

/// Authenticate and check a private candidate without exposing native routes.
/// Discovery, authentication and both RSD selectors share this exact deadline.
#[cfg(feature = "tunnel-private-ip")]
pub async fn prepare_owned_with_owner_at(
    udid: &str,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
    deadline: tokio::time::Instant,
) -> Result<super::PreparedConnectedDevice, CoreError> {
    super::existing_rsd::Clock::at(deadline)
        .run(connect_inner(
            udid,
            opts,
            Some(owner),
            Some(bank),
            super::activation_policy::Prepared { deadline, bank },
        ))
        .await
}

/// Private preparation through the existing direct USB RSD target selector.
#[cfg(feature = "tunnel-private-ip")]
pub async fn prepare_direct_usb_tunnel_owned_with_owner_at(
    udid: &str,
    rsd_ip: Option<&str>,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
    deadline: tokio::time::Instant,
) -> Result<super::PreparedConnectedDevice, CoreError> {
    super::existing_rsd::Clock::at(deadline)
        .run(connect_direct_usb_tunnel_inner(
            udid,
            rsd_ip,
            opts,
            Some(owner),
            Some(bank),
            super::activation_policy::Prepared { deadline, bank },
        ))
        .await
}

/// Private preparation through the existing trusted RemotePairing selector.
#[cfg(feature = "tunnel-private-ip")]
pub async fn prepare_remote_pairing_tunnel_owned_with_owner_at(
    udid: &str,
    host: Option<&str>,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
    deadline: tokio::time::Instant,
) -> Result<super::PreparedConnectedDevice, CoreError> {
    super::existing_rsd::Clock::at(deadline)
        .run(connect_remote_pairing_tunnel_inner(
            udid,
            host,
            opts,
            Some(owner),
            Some(bank),
            super::activation_policy::Prepared { deadline, bank },
        ))
        .await
}

/// Private preparation through the existing TCP lockdown authentication path.
#[cfg(feature = "tunnel-private-ip")]
pub async fn prepare_tcp_lockdown_tunnel_owned_with_owner_at(
    udid: &str,
    host: &str,
    opts: ConnectOptions,
    owner: &dyn TunnelOwner,
    bank: &std::sync::Arc<tokio::sync::Semaphore>,
    deadline: tokio::time::Instant,
) -> Result<super::PreparedConnectedDevice, CoreError> {
    super::existing_rsd::Clock::at(deadline)
        .run(connect_tcp_lockdown_tunnel_inner(
            udid,
            host,
            opts,
            Some(owner),
            Some(bank),
            super::activation_policy::Prepared { deadline, bank },
        ))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_mux_device_prefers_usb_when_multiple_transports_match() {
        let selected = select_mux_device(
            vec![
                crate::mux::MuxDevice {
                    device_id: 7,
                    serial_number: "test-udid".into(),
                    connection_type: "Network".into(),
                    product_id: 0,
                },
                crate::mux::MuxDevice {
                    device_id: 8,
                    serial_number: "test-udid".into(),
                    connection_type: "USB".into(),
                    product_id: 0,
                },
            ],
            "test-udid",
        )
        .expect("matching device should be selected");

        assert_eq!(selected.device_id, 8);
        assert_eq!(selected.connection_type, "USB");
    }

    #[test]
    fn select_mux_device_falls_back_to_non_usb_match() {
        let selected = select_mux_device(
            vec![crate::mux::MuxDevice {
                device_id: 9,
                serial_number: "test-udid".into(),
                connection_type: "Network".into(),
                product_id: 0,
            }],
            "test-udid",
        )
        .expect("network-only match should still be selected");

        assert_eq!(selected.device_id, 9);
        assert_eq!(selected.connection_type, "Network");
    }

    #[test]
    fn parse_host_and_optional_port_handles_ipv4_ipv6_brackets_and_errors() {
        assert_eq!(
            parse_host_and_optional_port("192.168.1.10", 49152).unwrap(),
            ("192.168.1.10".into(), 49152)
        );
        assert_eq!(
            parse_host_and_optional_port("192.168.1.10:50000", 49152).unwrap(),
            ("192.168.1.10".into(), 50000)
        );
        assert_eq!(
            parse_host_and_optional_port("device.local:49155", 49152).unwrap(),
            ("device.local".into(), 49155)
        );
        assert_eq!(
            parse_host_and_optional_port("fd00::1", 49152).unwrap(),
            ("fd00::1".into(), 49152)
        );
        assert_eq!(
            parse_host_and_optional_port("[fd00::1]", 49152).unwrap(),
            ("fd00::1".into(), 49152)
        );
        assert_eq!(
            parse_host_and_optional_port("[fd00::1]:58783", 49152).unwrap(),
            ("fd00::1".into(), 58783)
        );
        assert_eq!(
            parse_host_and_optional_port("[fe80::1%en0]:49152", 49152).unwrap(),
            ("fe80::1%en0".into(), 49152)
        );
        assert_eq!(
            parse_host_and_optional_port("fe80::1%eth0", 49152).unwrap(),
            ("fe80::1%eth0".into(), 49152)
        );

        for invalid in [
            "",
            "   ",
            ":49152",
            "192.168.1.10:0",
            "[fd00::1",
            "[fd00::1]:abc",
            "[fe80::1%]:49152",
        ] {
            assert!(
                parse_host_and_optional_port(invalid, 49152).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }

    #[test]
    fn remote_connect_config_debug_redacts_hosts_and_rsd_endpoint() {
        let cfg = super::super::RemoteConnectConfig {
            mobdev2_host: Some("10.20.30.40".into()),
            remotepairing_host: Some("fd00::dead:beef".into()),
            rsd_endpoint: Some(("192.0.2.5".parse().unwrap(), 58783)),
            connect_options: ConnectOptions::default(),
        };
        let rendered = format!("{cfg:?} {cfg:#?}");
        for secret in ["10.20.30.40", "fd00::dead:beef", "192.0.2.5", "58783"] {
            assert!(!rendered.contains(secret));
        }
        assert!(rendered.contains("rsd_configured: true"));
    }

    #[tokio::test]
    async fn connect_mobdev2_host_rejects_non_lockdown_port() {
        let err =
            match connect_mobdev2_host(Some("udid"), "127.0.0.1:12345", ConnectOptions::default())
                .await
            {
                Ok(_) => panic!("expected non-lockdown port error"),
                Err(err) => err,
            };
        assert!(matches!(err, CoreError::Unsupported(_)));
    }
}
