use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::mux::connection::{usbmuxd_socket_address, UsbmuxStream};
use crate::mux::protocol::*;
use crate::mux::{MuxDevice, MuxError};

/// Default maximum number of concurrent usbmuxd `Connect` probes issued by
/// [`probe_listening_ports`].
pub const DEFAULT_PORT_PROBE_CONCURRENCY: usize = 24;

/// usbmuxd client for device discovery and connection.
pub struct MuxClient {
    stream: UsbmuxStream,
    tag: u32,
}

impl MuxClient {
    /// Connect to the local usbmuxd daemon.
    pub async fn connect() -> Result<Self, MuxError> {
        let addr = usbmuxd_socket_address();
        Self::connect_at(&addr).await
    }

    /// Connect to a specific usbmuxd endpoint address (e.g. `tcp://127.0.0.1:27015`
    /// or `unix:///var/run/usbmuxd`).
    pub async fn connect_at(addr: &str) -> Result<Self, MuxError> {
        let stream = UsbmuxStream::connect(addr).await?;
        Ok(Self { stream, tag: 1 })
    }

    /// List all currently connected devices.
    pub async fn list_devices(&mut self) -> Result<Vec<MuxDevice>, MuxError> {
        let req = ListDevicesRequest {
            message_type: "ListDevices",
            prog_name: "ios-rs",
            client_version_string: "ios-rs-0.1",
        };
        let tag = self.next_tag();
        send_plist(&mut self.stream, &req, tag).await?;
        let resp: DeviceList = recv_plist(&mut self.stream).await?;
        Ok(resp
            .device_list
            .into_iter()
            .map(MuxDevice::from_raw)
            .collect())
    }

    /// Read the system BUID from usbmuxd.
    pub async fn read_buid(&mut self) -> Result<String, MuxError> {
        let req = ReadBuidRequest {
            message_type: "ReadBUID",
            prog_name: "ios-rs",
            client_version_string: "ios-rs-0.1",
            bundle_id: "rs.ios",
            lib_usbmux_version: 3,
        };
        let tag = self.next_tag();
        send_plist(&mut self.stream, &req, tag).await?;
        let resp: ReadBuidResponse = recv_plist(&mut self.stream).await?;
        Ok(resp.buid)
    }

    /// Send ReadPairRecord to usbmuxd (acknowledgment only; pair record is loaded from filesystem).
    pub async fn read_pair_record(&mut self, udid: &str) -> Result<(), MuxError> {
        let req = ReadPairRecordRequest {
            message_type: "ReadPairRecord",
            prog_name: "ios-rs",
            client_version_string: "ios-rs-0.1",
            bundle_id: "rs.ios",
            lib_usbmux_version: 3,
            pair_record_id: udid.to_string(),
        };
        let tag = self.next_tag();
        send_plist(&mut self.stream, &req, tag).await?;
        let _: plist::Value = recv_plist(&mut self.stream).await?;
        Ok(())
    }

    /// Connect the stream to a device port. Consumes self; returns the raw stream.
    pub async fn connect_to_port(
        mut self,
        device_id: u32,
        port: u16,
    ) -> Result<UsbmuxStream, MuxError> {
        // usbmux always wants the port byte-swapped, matching go-ios Ntohs;
        // `to_be()` is a no-op on big-endian hosts.
        let be_port = port.swap_bytes();
        let req = ConnectRequest {
            message_type: "Connect",
            prog_name: "ios-rs",
            client_version_string: "ios-rs-0.1",
            bundle_id: "rs.ios",
            lib_usbmux_version: 3,
            device_id,
            port_number: be_port,
        };
        let tag = self.next_tag();
        send_plist(&mut self.stream, &req, tag).await?;
        let resp: ConnectResponse = recv_plist(&mut self.stream).await?;
        if resp.number != 0 {
            return Err(MuxError::Protocol(format!(
                "usbmuxd connect failed: code {}",
                resp.number
            )));
        }
        Ok(self.stream)
    }

    /// Probe a range/collection of TCP ports on the target device via usbmuxd
    /// using bounded concurrency ([`DEFAULT_PORT_PROBE_CONCURRENCY`]).
    ///
    /// Returns the sorted list of ports that accepted a usbmuxd `Connect`.
    pub async fn probe_listening_ports(
        udid: &str,
        port_range: impl IntoIterator<Item = u16>,
        timeout: Duration,
    ) -> Result<Vec<u16>, MuxError> {
        probe_listening_ports(udid, port_range, timeout).await
    }

    /// Probe a range/collection of TCP ports on the target device with an explicit
    /// concurrency bound.
    pub async fn probe_listening_ports_with_concurrency(
        udid: &str,
        port_range: impl IntoIterator<Item = u16>,
        timeout: Duration,
        max_concurrency: usize,
    ) -> Result<Vec<u16>, MuxError> {
        probe_listening_ports_with_concurrency(udid, port_range, timeout, max_concurrency).await
    }

    /// Probe a range/collection of TCP ports against an explicit usbmuxd endpoint.
    pub async fn probe_listening_ports_at(
        usbmux_addr: &str,
        udid: &str,
        port_range: impl IntoIterator<Item = u16>,
        timeout: Duration,
        max_concurrency: usize,
    ) -> Result<Vec<u16>, MuxError> {
        probe_listening_ports_at(usbmux_addr, udid, port_range, timeout, max_concurrency).await
    }

    fn next_tag(&mut self) -> u32 {
        let t = self.tag;
        self.tag += 1;
        t
    }
}

/// Concurrency-bounded async port prober over usbmuxd for detecting listening
/// device TCP ports (e.g. Unity profiler ports `55000..55510`).
///
/// Resolves `udid` once via `ListDevices`, then probes each port concurrently
/// bounded by a [`Semaphore`] ([`DEFAULT_PORT_PROBE_CONCURRENCY`] permits),
/// enforcing `timeout` per port probe. Returns listening ports sorted ascending.
pub async fn probe_listening_ports(
    udid: &str,
    port_range: impl IntoIterator<Item = u16>,
    timeout: Duration,
) -> Result<Vec<u16>, MuxError> {
    let addr = usbmuxd_socket_address();
    probe_listening_ports_at(
        &addr,
        udid,
        port_range,
        timeout,
        DEFAULT_PORT_PROBE_CONCURRENCY,
    )
    .await
}

/// Concurrency-bounded async port prober over usbmuxd with a caller-specified
/// semaphore concurrency limit.
pub async fn probe_listening_ports_with_concurrency(
    udid: &str,
    port_range: impl IntoIterator<Item = u16>,
    timeout: Duration,
    max_concurrency: usize,
) -> Result<Vec<u16>, MuxError> {
    let addr = usbmuxd_socket_address();
    probe_listening_ports_at(&addr, udid, port_range, timeout, max_concurrency).await
}

/// Concurrency-bounded async port prober against an explicit usbmuxd endpoint
/// (e.g. `tcp://127.0.0.1:27015` or a loopback mock server in tests).
pub async fn probe_listening_ports_at(
    usbmux_addr: &str,
    udid: &str,
    port_range: impl IntoIterator<Item = u16>,
    timeout: Duration,
    max_concurrency: usize,
) -> Result<Vec<u16>, MuxError> {
    if timeout.is_zero() {
        return Err(MuxError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "port probe timeout must be greater than zero",
        )));
    }
    if max_concurrency == 0 {
        return Err(MuxError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "port probe max_concurrency must be at least 1",
        )));
    }

    let mut discovery = MuxClient::connect_at(usbmux_addr).await?;
    let devices = discovery.list_devices().await?;
    let device = select_mux_device_by_udid(devices, udid)
        .ok_or_else(|| MuxError::DeviceNotFound(udid.to_string()))?;
    let device_id = device.device_id;
    drop(discovery);

    let semaphore = Arc::new(Semaphore::new(max_concurrency));
    let mut join_set = JoinSet::new();
    let mut listening = Vec::new();

    for port in port_range {
        while let Some(completed) = join_set.try_join_next() {
            if let Ok(Some(open_port)) = completed {
                listening.push(open_port);
            }
        }
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MuxError::Protocol("port probe semaphore closed".into()))?;
        let addr = usbmux_addr.to_string();
        join_set.spawn(async move {
            let _permit = permit;
            probe_single_port(&addr, device_id, port, timeout).await
        });
    }

    while let Some(completed) = join_set.join_next().await {
        if let Ok(Some(open_port)) = completed {
            listening.push(open_port);
        }
    }

    listening.sort_unstable();
    listening.dedup();
    Ok(listening)
}

fn select_mux_device_by_udid(devices: Vec<MuxDevice>, udid: &str) -> Option<MuxDevice> {
    let mut fallback = None;
    for device in devices {
        if device.serial_number != udid {
            continue;
        }
        if device.connection_type == "USB" {
            return Some(device);
        }
        if fallback.is_none() {
            fallback = Some(device);
        }
    }
    fallback
}

async fn probe_single_port(
    usbmux_addr: &str,
    device_id: u32,
    port: u16,
    per_port_timeout: Duration,
) -> Option<u16> {
    let probe = async {
        let client = MuxClient::connect_at(usbmux_addr).await.ok()?;
        let stream = client.connect_to_port(device_id, port).await.ok()?;
        drop(stream);
        Some(port)
    };
    tokio::time::timeout(per_port_timeout, probe)
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{classify_error, CoreError, ErrorClass};
    use std::{error::Error, io, time::Duration};
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    #[tokio::test]
    async fn actual_root_read_buid_keeps_request_and_native_response_fault_or_success() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for malformed in [true, false] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
                let device = tokio::spawn(async move {
                    let (mut peer, _) = listener.accept().await.unwrap();
                    let request: plist::Dictionary = recv_plist(&mut peer).await.unwrap();
                    assert_eq!(request["MessageType"].as_string(), Some("ReadBUID"));
                    assert_eq!(request["ProgName"].as_string(), Some("ios-rs"));
                    assert_eq!(
                        request["ClientVersionString"].as_string(),
                        Some("ios-rs-0.1")
                    );
                    assert_eq!(request["BundleId"].as_string(), Some("rs.ios"));
                    assert_eq!(request["kLibUSBMuxVersion"].as_unsigned_integer(), Some(3));
                    if malformed {
                        peer.write_all(&encode_message(b"<plist><dict>owned-private", 1).unwrap())
                            .await
                            .unwrap();
                    } else {
                        send_plist(
                            &mut peer,
                            &plist::Dictionary::from_iter([("BUID", "owned-buid")]),
                            1,
                        )
                        .await
                        .unwrap();
                    }
                    peer.shutdown().await.unwrap();
                });
                // Construct from the owned endpoint without changing process-wide environment.
                let mut client = crate::MuxClient {
                    stream: UsbmuxStream::connect(&endpoint).await.unwrap(),
                    tag: 1,
                };
                let result = client.read_buid().await;
                if malformed {
                    let error = result.unwrap_err();
                    assert_eq!(classify_error(&error), ErrorClass::Protocol);
                    let MuxError::Io(source) = &error else {
                        panic!("native response lost")
                    };
                    assert_eq!(source.kind(), io::ErrorKind::InvalidData);
                    assert!(source.source().unwrap().is::<plist::Error>());
                    assert_eq!(CoreError::from(error).class(), ErrorClass::Protocol);
                } else {
                    assert_eq!(result.unwrap(), "owned-buid");
                }
                assert_eq!(client.tag, 2);
                device.await.unwrap();
                drop(client);
            }
        })
        .await
        .expect("bounded owned public BUID exchange");
    }

    #[tokio::test]
    async fn probe_listening_ports_detects_open_ports_respects_semaphore_and_isolates_timeouts() {
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("tcp://{}", listener.local_addr().unwrap());

        let open_ports: Arc<HashSet<u16>> = Arc::new([55003, 55017, 55042].into_iter().collect());
        let stall_port: u16 = 55025;
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let active_srv = Arc::clone(&active);
        let peak_srv = Arc::clone(&peak);
        let open_srv = Arc::clone(&open_ports);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut peer, _)) = listener.accept().await else {
                    break;
                };
                let active_conn = Arc::clone(&active_srv);
                let peak_conn = Arc::clone(&peak_srv);
                let open_conn = Arc::clone(&open_srv);
                tokio::spawn(async move {
                    let Ok(req): Result<plist::Dictionary, _> = recv_plist(&mut peer).await else {
                        return;
                    };
                    match req.get("MessageType").and_then(plist::Value::as_string) {
                        Some("ListDevices") => {
                            let resp = plist::Dictionary::from_iter([(
                                "DeviceList".to_string(),
                                plist::Value::Array(vec![
                                    // Put Network entry first to verify USB preference (DeviceID 77)
                                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                                        ("DeviceID".to_string(), plist::Value::Integer(11.into())),
                                        (
                                            "Properties".to_string(),
                                            plist::Value::Dictionary(plist::Dictionary::from_iter(
                                                [
                                                    (
                                                        "SerialNumber".to_string(),
                                                        plist::Value::String("target-udid".into()),
                                                    ),
                                                    (
                                                        "ConnectionType".to_string(),
                                                        plist::Value::String("Network".into()),
                                                    ),
                                                ],
                                            )),
                                        ),
                                    ])),
                                    plist::Value::Dictionary(plist::Dictionary::from_iter([
                                        ("DeviceID".to_string(), plist::Value::Integer(77.into())),
                                        (
                                            "Properties".to_string(),
                                            plist::Value::Dictionary(plist::Dictionary::from_iter(
                                                [
                                                    (
                                                        "SerialNumber".to_string(),
                                                        plist::Value::String("target-udid".into()),
                                                    ),
                                                    (
                                                        "ConnectionType".to_string(),
                                                        plist::Value::String("USB".into()),
                                                    ),
                                                ],
                                            )),
                                        ),
                                    ])),
                                ]),
                            )]);
                            let _ = send_plist(&mut peer, &resp, 1).await;
                        }
                        Some("Connect") => {
                            let now = active_conn.fetch_add(1, Ordering::SeqCst) + 1;
                            peak_conn.fetch_max(now, Ordering::SeqCst);

                            let dev_id = req
                                .get("DeviceID")
                                .and_then(plist::Value::as_unsigned_integer)
                                .unwrap_or(0);
                            let raw_port = req
                                .get("PortNumber")
                                .and_then(plist::Value::as_unsigned_integer)
                                .unwrap_or(0) as u16;
                            let port = raw_port.swap_bytes();

                            if port == stall_port {
                                let mut discard = [0u8; 1];
                                tokio::select! {
                                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                                    _ = peer.read(&mut discard) => {}
                                }
                            } else {
                                tokio::time::sleep(Duration::from_millis(15)).await;
                                let number: u64 = if dev_id == 77 && open_conn.contains(&port) {
                                    0
                                } else {
                                    3
                                };
                                let resp = plist::Dictionary::from_iter([
                                    (
                                        "MessageType".to_string(),
                                        plist::Value::String("Result".into()),
                                    ),
                                    ("Number".to_string(), plist::Value::Integer(number.into())),
                                ]);
                                let _ = send_plist(&mut peer, &resp, 1).await;
                            }

                            active_conn.fetch_sub(1, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                });
            }
        });

        let max_concurrency = 6;
        let found = MuxClient::probe_listening_ports_at(
            &endpoint,
            "target-udid",
            55000..55050,
            Duration::from_millis(150),
            max_concurrency,
        )
        .await
        .unwrap();

        assert_eq!(found, vec![55003, 55017, 55042]);
        let observed_peak = peak.load(Ordering::SeqCst);
        assert!(
            observed_peak <= max_concurrency,
            "peak concurrency {observed_peak} exceeded semaphore bound {max_concurrency}"
        );
        assert!(
            observed_peak >= 2,
            "expected concurrent port probes, observed peak {observed_peak}"
        );

        // Empty range returns empty after resolving device
        let empty = probe_listening_ports_at(
            &endpoint,
            "target-udid",
            std::iter::empty(),
            Duration::from_millis(150),
            max_concurrency,
        )
        .await
        .unwrap();
        assert!(empty.is_empty());

        // Unknown UDID returns DeviceNotFound
        let missing = probe_listening_ports_at(
            &endpoint,
            "missing-udid",
            55000..55002,
            Duration::from_millis(150),
            max_concurrency,
        )
        .await
        .unwrap_err();
        assert!(matches!(missing, MuxError::DeviceNotFound(_)));
        assert_eq!(classify_error(&missing), ErrorClass::DeviceNotFound);

        // Zero timeout and zero concurrency fail with InvalidInput
        let zero_timeout = probe_listening_ports_at(
            &endpoint,
            "target-udid",
            55000..55002,
            Duration::ZERO,
            max_concurrency,
        )
        .await
        .unwrap_err();
        assert_eq!(classify_error(&zero_timeout), ErrorClass::InvalidInput);

        let zero_conc = probe_listening_ports_at(
            &endpoint,
            "target-udid",
            55000..55002,
            Duration::from_millis(150),
            0,
        )
        .await
        .unwrap_err();
        assert_eq!(classify_error(&zero_conc), ErrorClass::InvalidInput);

        server.abort();
    }
}
