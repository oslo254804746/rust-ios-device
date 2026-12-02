use std::net::{Ipv4Addr, Ipv6Addr};

use tokio::io::{AsyncRead, AsyncWrite};

use crate::services::dtx::codec::{DtxConnection, DtxError};
use crate::services::dtx::shared::{DtxChannelHandle, SharedDtxConnection};
use crate::services::dtx::types::{DtxMessage, DtxPayload, NSObject};

const MESSAGE_TYPE_INTERFACE_DETECTION: u64 = 0;
const MESSAGE_TYPE_CONNECTION_DETECTION: u64 = 1;
const MESSAGE_TYPE_CONNECTION_UPDATE: u64 = 2;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SocketAddress {
    pub family: u8,
    pub port: u16,
    pub address: String,
    pub flow_info: Option<u32>,
    pub scope_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InterfaceDetectionEvent {
    pub interface_index: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConnectionDetectionEvent {
    pub local_address: SocketAddress,
    pub remote_address: SocketAddress,
    pub interface_index: u64,
    pub pid: u64,
    pub recv_buffer_size: u64,
    pub recv_buffer_used: u64,
    pub serial_number: u64,
    pub kind: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConnectionUpdateEvent {
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_dups: u64,
    pub rx_ooo: u64,
    pub tx_retx: u64,
    pub min_rtt: u64,
    pub avg_rtt: u64,
    pub connection_serial: u64,
    pub time: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NetworkMonitorEvent {
    InterfaceDetection(InterfaceDetectionEvent),
    ConnectionDetection(ConnectionDetectionEvent),
    ConnectionUpdate(ConnectionUpdateEvent),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkMonitorConfig {
    /// Invoke `replayLastRecordedSession` before `startMonitoring`.
    pub replay_last_recorded_session: bool,
}

pub struct NetworkMonitorClient<S> {
    conn: DtxConnection<S>,
    channel_code: i32,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> NetworkMonitorClient<S> {
    pub async fn connect(stream: S) -> Result<Self, DtxError> {
        Self::connect_with_config(stream, &NetworkMonitorConfig::default()).await
    }

    pub async fn connect_with_config(
        stream: S,
        config: &NetworkMonitorConfig,
    ) -> Result<Self, DtxError> {
        let mut conn = DtxConnection::new(stream);
        let channel_code = conn.request_channel(super::NETWORK_MONITOR_SVC).await?;
        if config.replay_last_recorded_session {
            let replay_reply = conn
                .method_call(channel_code, "replayLastRecordedSession", &[])
                .await?;
            if matches!(replay_reply.payload, DtxPayload::Error(_)) {
                // Newer iOS versions (observed on iOS 27.2.1 DTNetworkingService) do not
                // respond to `replayLastRecordedSession` and return an NSError DTX reply.
                // Match py-ios-device behavior by ignoring the peer error reply
                // and proceeding with `startMonitoring`.
                tracing::debug!(
                    channel_code,
                    identifier = replay_reply.identifier,
                    "replayLastRecordedSession rejected by peer; continuing with startMonitoring"
                );
            }
        }
        conn.method_call_async(channel_code, "startMonitoring", &[])
            .await?;
        Ok(Self { conn, channel_code })
    }

    pub async fn start(stream: S) -> Result<Self, DtxError> {
        Self::connect(stream).await
    }

    pub async fn start_with_config(
        stream: S,
        config: &NetworkMonitorConfig,
    ) -> Result<Self, DtxError> {
        Self::connect_with_config(stream, config).await
    }

    pub fn channel_code(&self) -> i32 {
        self.channel_code
    }

    pub async fn next_event(&mut self) -> Result<NetworkMonitorEvent, DtxError> {
        loop {
            let msg = self.conn.recv().await?;
            if msg.expects_reply {
                self.conn.send_ack(&msg).await?;
            }
            if let Some(event) = parse_network_message(&msg)? {
                return Ok(event);
            }
        }
    }

    pub async fn stop(&mut self) -> Result<(), DtxError> {
        self.conn
            .method_call(self.channel_code, "stopMonitoring", &[])
            .await?;
        Ok(())
    }
}

/// Network monitor client running on a multiplexed [`SharedDtxConnection`].
pub struct SharedNetworkMonitorClient {
    channel: DtxChannelHandle,
}

impl SharedNetworkMonitorClient {
    pub async fn connect(conn: &SharedDtxConnection) -> Result<Self, DtxError> {
        Self::connect_with_config(conn, &NetworkMonitorConfig::default()).await
    }

    pub async fn connect_with_config(
        conn: &SharedDtxConnection,
        config: &NetworkMonitorConfig,
    ) -> Result<Self, DtxError> {
        let channel = conn.request_channel(super::NETWORK_MONITOR_SVC).await?;
        if config.replay_last_recorded_session {
            let replay_reply = channel
                .method_call("replayLastRecordedSession", &[])
                .await?;
            if matches!(replay_reply.payload, DtxPayload::Error(_)) {
                tracing::debug!(
                    channel_code = channel.channel_code(),
                    identifier = replay_reply.identifier,
                    "shared replayLastRecordedSession rejected by peer; continuing with startMonitoring"
                );
            }
        }
        channel.method_call_async("startMonitoring", &[]).await?;
        Ok(Self { channel })
    }

    pub async fn start(conn: &SharedDtxConnection) -> Result<Self, DtxError> {
        Self::connect(conn).await
    }

    pub async fn start_with_config(
        conn: &SharedDtxConnection,
        config: &NetworkMonitorConfig,
    ) -> Result<Self, DtxError> {
        Self::connect_with_config(conn, config).await
    }

    pub fn channel_code(&self) -> i32 {
        self.channel.channel_code()
    }

    pub async fn next_event(&mut self) -> Result<NetworkMonitorEvent, DtxError> {
        loop {
            let msg = self.channel.recv().await?;
            if msg.expects_reply {
                self.channel.send_ack(&msg).await?;
            }
            if let Some(event) = parse_network_message(&msg)? {
                return Ok(event);
            }
        }
    }

    pub async fn stop(&mut self) -> Result<(), DtxError> {
        self.channel.method_call("stopMonitoring", &[]).await?;
        Ok(())
    }
}

fn parse_network_message(msg: &DtxMessage) -> Result<Option<NetworkMonitorEvent>, DtxError> {
    let Some((kind, args)) = extract_event_tuple(&msg.payload)? else {
        return Ok(None);
    };

    let event = match kind {
        MESSAGE_TYPE_INTERFACE_DETECTION => {
            let Some(interface_index) = args.first().and_then(as_u64) else {
                return Ok(None);
            };
            let Some(name) = args.get(1).and_then(as_string) else {
                return Ok(None);
            };
            NetworkMonitorEvent::InterfaceDetection(InterfaceDetectionEvent {
                interface_index,
                name,
            })
        }
        MESSAGE_TYPE_CONNECTION_DETECTION => {
            if args.len() < 8 {
                return Ok(None);
            }
            let Ok(local_address) = parse_socket_address(&args[0]) else {
                return Ok(None);
            };
            let Ok(remote_address) = parse_socket_address(&args[1]) else {
                return Ok(None);
            };
            let Some(interface_index) = as_u64(&args[2]) else {
                return Ok(None);
            };
            let Some(pid) = as_u64(&args[3]) else {
                return Ok(None);
            };
            let Some(recv_buffer_size) = as_u64(&args[4]) else {
                return Ok(None);
            };
            let Some(recv_buffer_used) = as_u64(&args[5]) else {
                return Ok(None);
            };
            let Some(serial_number) = as_u64(&args[6]) else {
                return Ok(None);
            };
            let Some(kind) = as_u64(&args[7]) else {
                return Ok(None);
            };
            NetworkMonitorEvent::ConnectionDetection(ConnectionDetectionEvent {
                local_address,
                remote_address,
                interface_index,
                pid,
                recv_buffer_size,
                recv_buffer_used,
                serial_number,
                kind,
            })
        }
        MESSAGE_TYPE_CONNECTION_UPDATE => {
            if args.len() < 4 {
                return Ok(None);
            }
            let Some(rx_packets) = as_u64_or_null(&args[0]) else {
                return Ok(None);
            };
            let Some(rx_bytes) = as_u64_or_null(&args[1]) else {
                return Ok(None);
            };
            let Some(tx_packets) = as_u64_or_null(&args[2]) else {
                return Ok(None);
            };
            let Some(tx_bytes) = as_u64_or_null(&args[3]) else {
                return Ok(None);
            };
            let rx_dups = optional_extended_u64(&args, 4);
            let rx_ooo = optional_extended_u64(&args, 5);
            let tx_retx = optional_extended_u64(&args, 6);
            let min_rtt = optional_extended_u64(&args, 7);
            let avg_rtt = optional_extended_u64(&args, 8);
            let connection_serial = optional_extended_u64(&args, 9);
            let time = optional_extended_u64(&args, 10);
            NetworkMonitorEvent::ConnectionUpdate(ConnectionUpdateEvent {
                rx_packets,
                rx_bytes,
                tx_packets,
                tx_bytes,
                rx_dups,
                rx_ooo,
                tx_retx,
                min_rtt,
                avg_rtt,
                connection_serial,
                time,
            })
        }
        _ => return Ok(None),
    };

    Ok(Some(event))
}

fn extract_event_tuple(payload: &DtxPayload) -> Result<Option<(u64, Vec<NSObject>)>, DtxError> {
    match payload {
        DtxPayload::MethodInvocation { selector, args } => {
            if let Ok(kind) = selector.parse::<u64>() {
                return Ok(Some((kind, args.clone())));
            }
            if let Some((kind, values)) = event_tuple_from_objects(args) {
                return Ok(Some((kind, values)));
            }
            Ok(None)
        }
        DtxPayload::Response(value) => Ok(event_tuple_from_value(value)),
        DtxPayload::Raw(bytes) => match super::unarchive_raw_payload(bytes) {
            Some(value) => Ok(event_tuple_from_value(&value)),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

fn event_tuple_from_value(value: &NSObject) -> Option<(u64, Vec<NSObject>)> {
    match value {
        NSObject::Array(values) => event_tuple_from_objects(values),
        _ => None,
    }
}

fn event_tuple_from_objects(values: &[NSObject]) -> Option<(u64, Vec<NSObject>)> {
    if values.len() < 2 {
        return None;
    }
    let kind = as_u64(&values[0])?;
    match &values[1] {
        NSObject::Array(items) => Some((kind, items.clone())),
        _ => Some((kind, values[1..].to_vec())),
    }
}

fn parse_socket_address(value: &NSObject) -> Result<SocketAddress, DtxError> {
    let data = match value {
        NSObject::Data(bytes) => bytes,
        other => {
            return Err(DtxError::Protocol(format!(
                "socket address expected NSData, got {other:?}"
            )))
        }
    };

    if data.len() < 4 {
        return Err(DtxError::Protocol(
            "socket address payload too short".into(),
        ));
    }

    let length = data[0] as usize;
    let family = data[1];
    let port = u16::from_be_bytes([data[2], data[3]]);

    match length {
        0x10 if data.len() >= 16 => {
            let address = Ipv4Addr::new(data[4], data[5], data[6], data[7]).to_string();
            Ok(SocketAddress {
                family,
                port,
                address,
                flow_info: None,
                scope_id: None,
            })
        }
        0x1C if data.len() >= 28 => {
            let flow_info = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
            let mut address = [0u8; 16];
            address.copy_from_slice(&data[8..24]);
            let scope_id = u32::from_le_bytes([data[24], data[25], data[26], data[27]]);
            Ok(SocketAddress {
                family,
                port,
                address: Ipv6Addr::from(address).to_string(),
                flow_info: Some(flow_info),
                scope_id: Some(scope_id),
            })
        }
        _ => Err(DtxError::Protocol(format!(
            "unsupported socket address length {length}"
        ))),
    }
}

fn as_u64(value: &NSObject) -> Option<u64> {
    match value {
        NSObject::Uint(value) => Some(*value),
        NSObject::Int(value) if *value >= 0 => Some(*value as u64),
        _ => None,
    }
}

fn as_u64_or_null(value: &NSObject) -> Option<u64> {
    match value {
        NSObject::Null => Some(0),
        other => as_u64(other),
    }
}

fn optional_extended_u64(args: &[NSObject], index: usize) -> u64 {
    args.get(index)
        .and_then(|value| match value {
            NSObject::Null => Some(0),
            NSObject::Double(v) if v.is_finite() && *v >= 0.0 => Some(v.round() as u64),
            other => as_u64(other),
        })
        .unwrap_or(0)
}

fn as_string(value: &NSObject) -> Option<String> {
    match value {
        NSObject::String(value) => Some(value.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    #[test]
    fn parses_interface_detection_payload() {
        let msg = DtxMessage {
            identifier: 1,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(0),
                NSObject::Array(vec![NSObject::Int(3), NSObject::String("en0".into())]),
            ])),
        };

        let event = parse_network_message(&msg).unwrap().unwrap();
        assert_eq!(
            event,
            NetworkMonitorEvent::InterfaceDetection(InterfaceDetectionEvent {
                interface_index: 3,
                name: "en0".into(),
            })
        );
    }

    #[test]
    fn parses_connection_detection_payload() {
        let msg = DtxMessage {
            identifier: 1,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(1),
                NSObject::Array(vec![
                    NSObject::Data(Bytes::from_static(&[
                        0x10, 0x02, 0x00, 0x50, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0,
                    ])),
                    NSObject::Data(Bytes::from_static(&[
                        0x10, 0x02, 0x01, 0xbb, 8, 8, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0,
                    ])),
                    NSObject::Int(2),
                    NSObject::Int(123),
                    NSObject::Int(4096),
                    NSObject::Int(512),
                    NSObject::Int(99),
                    NSObject::Int(1),
                ]),
            ])),
        };

        let event = parse_network_message(&msg).unwrap().unwrap();
        match event {
            NetworkMonitorEvent::ConnectionDetection(event) => {
                assert_eq!(event.local_address.address, "127.0.0.1");
                assert_eq!(event.local_address.port, 80);
                assert_eq!(event.remote_address.address, "8.8.8.8");
                assert_eq!(event.remote_address.port, 443);
                assert_eq!(event.pid, 123);
                assert_eq!(event.serial_number, 99);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_connection_update_payload() {
        let msg = DtxMessage {
            identifier: 1,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(2),
                NSObject::Array(vec![
                    NSObject::Int(1),
                    NSObject::Int(2),
                    NSObject::Int(3),
                    NSObject::Int(4),
                    NSObject::Int(5),
                    NSObject::Int(6),
                    NSObject::Int(7),
                    NSObject::Int(8),
                    NSObject::Int(9),
                    NSObject::Int(10),
                    NSObject::Int(11),
                ]),
            ])),
        };

        let event = parse_network_message(&msg).unwrap().unwrap();
        match event {
            NetworkMonitorEvent::ConnectionUpdate(event) => {
                assert_eq!(event.rx_packets, 1);
                assert_eq!(event.tx_bytes, 4);
                assert_eq!(event.connection_serial, 10);
                assert_eq!(event.time, 11);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_connection_update_with_null_fields_and_unidirectional_traffic() {
        // Real devices frequently emit NSNull for inactive direction counters or missing RTT.
        let rx_only = DtxMessage {
            identifier: 2,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(2),
                NSObject::Array(vec![
                    NSObject::Int(12),
                    NSObject::Uint(4096),
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Int(77),
                    NSObject::Int(123456),
                ]),
            ])),
        };
        let event = parse_network_message(&rx_only).unwrap().unwrap();
        assert_eq!(
            event,
            NetworkMonitorEvent::ConnectionUpdate(ConnectionUpdateEvent {
                rx_packets: 12,
                rx_bytes: 4096,
                tx_packets: 0,
                tx_bytes: 0,
                rx_dups: 0,
                rx_ooo: 0,
                tx_retx: 0,
                min_rtt: 0,
                avg_rtt: 0,
                connection_serial: 77,
                time: 123456,
            })
        );

        let tx_only = DtxMessage {
            identifier: 3,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(2),
                NSObject::Array(vec![
                    NSObject::Null,
                    NSObject::Null,
                    NSObject::Uint(8),
                    NSObject::Uint(2048),
                    NSObject::Int(1),
                    NSObject::Null,
                    NSObject::Int(2),
                    NSObject::Double(12.6),
                    NSObject::Null,
                    NSObject::Uint(88),
                    NSObject::String("<NSDate>".into()),
                ]),
            ])),
        };
        let event = parse_network_message(&tx_only).unwrap().unwrap();
        assert_eq!(
            event,
            NetworkMonitorEvent::ConnectionUpdate(ConnectionUpdateEvent {
                rx_packets: 0,
                rx_bytes: 0,
                tx_packets: 8,
                tx_bytes: 2048,
                rx_dups: 1,
                rx_ooo: 0,
                tx_retx: 2,
                min_rtt: 13,
                avg_rtt: 0,
                connection_serial: 88,
                time: 0,
            })
        );
    }

    #[test]
    fn parses_short_connection_update_and_rejects_fewer_than_four_or_invalid_core_args() {
        let four_args = DtxMessage {
            identifier: 4,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(2),
                NSObject::Array(vec![
                    NSObject::Int(5),
                    NSObject::Int(1024),
                    NSObject::Null,
                    NSObject::Int(256),
                ]),
            ])),
        };
        let event = parse_network_message(&four_args).unwrap().unwrap();
        assert_eq!(
            event,
            NetworkMonitorEvent::ConnectionUpdate(ConnectionUpdateEvent {
                rx_packets: 5,
                rx_bytes: 1024,
                tx_packets: 0,
                tx_bytes: 256,
                rx_dups: 0,
                rx_ooo: 0,
                tx_retx: 0,
                min_rtt: 0,
                avg_rtt: 0,
                connection_serial: 0,
                time: 0,
            })
        );

        let too_short = DtxMessage {
            identifier: 5,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(2),
                NSObject::Array(vec![NSObject::Int(1), NSObject::Int(2), NSObject::Int(3)]),
            ])),
        };
        assert_eq!(parse_network_message(&too_short).unwrap(), None);

        let invalid_core = DtxMessage {
            identifier: 6,
            conversation_idx: 0,
            channel_code: 4,
            expects_reply: false,
            payload: DtxPayload::Response(NSObject::Array(vec![
                NSObject::Int(2),
                NSObject::Array(vec![
                    NSObject::String("not-a-number".into()),
                    NSObject::Int(2),
                    NSObject::Int(3),
                    NSObject::Int(4),
                ]),
            ])),
        };
        assert_eq!(parse_network_message(&invalid_core).unwrap(), None);
    }

    fn archive_connection_update_with_nulls() -> Vec<u8> {
        use plist::{Dictionary, Uid, Value};

        // Build an NSKeyedArchiver NSArray: [2, [10, 2048, $null, $null]]
        let mut inner_class = Dictionary::new();
        inner_class.insert("$classname".into(), Value::String("NSArray".into()));
        inner_class.insert(
            "$classes".into(),
            Value::Array(vec![
                Value::String("NSArray".into()),
                Value::String("NSObject".into()),
            ]),
        );

        let mut inner_arr = Dictionary::new();
        inner_arr.insert("$class".into(), Value::Uid(Uid::new(6)));
        inner_arr.insert(
            "NS.objects".into(),
            Value::Array(vec![
                Value::Uid(Uid::new(3)),
                Value::Uid(Uid::new(4)),
                Value::Uid(Uid::new(0)), // $null
                Value::Uid(Uid::new(0)), // $null
            ]),
        );

        let mut outer_arr = Dictionary::new();
        outer_arr.insert("$class".into(), Value::Uid(Uid::new(6)));
        outer_arr.insert(
            "NS.objects".into(),
            Value::Array(vec![Value::Uid(Uid::new(2)), Value::Uid(Uid::new(5))]),
        );

        let objects = vec![
            Value::String("$null".into()),  // 0
            Value::Dictionary(outer_arr),   // 1 (root)
            Value::Integer(2.into()),       // 2 (MESSAGE_TYPE_CONNECTION_UPDATE)
            Value::Integer(10.into()),      // 3 (rx_packets)
            Value::Integer(2048.into()),    // 4 (rx_bytes)
            Value::Dictionary(inner_arr),   // 5 (4-element payload with $null)
            Value::Dictionary(inner_class), // 6 (NSArray class)
        ];

        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));
        let mut doc = Dictionary::new();
        doc.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
        doc.insert("$version".into(), Value::Integer(100000.into()));
        doc.insert("$top".into(), Value::Dictionary(top));
        doc.insert("$objects".into(), Value::Array(objects));

        let mut out = Vec::new();
        plist::to_writer_binary(&mut out, &Value::Dictionary(doc)).unwrap();
        out
    }

    #[tokio::test]
    async fn connect_with_config_optionally_calls_replay_and_receives_null_update() {
        use tokio::io::AsyncWriteExt;

        use crate::services::dtx::{encode_dtx, read_dtx_frame};

        for replay in [false, true] {
            let (client_stream, mut server) = tokio::io::duplex(8192);
            let cfg = NetworkMonitorConfig {
                replay_last_recorded_session: replay,
            };

            let client_task = tokio::spawn(async move {
                let mut client = if replay {
                    NetworkMonitorClient::start_with_config(client_stream, &cfg)
                        .await
                        .unwrap()
                } else {
                    NetworkMonitorClient::connect(client_stream).await.unwrap()
                };
                let event = client.next_event().await.unwrap();
                client.stop().await.unwrap();
                event
            });

            let req_ch = read_dtx_frame(&mut server).await.unwrap();
            assert!(matches!(
                req_ch.payload,
                DtxPayload::MethodInvocation { ref selector, .. }
                    if selector == "_requestChannelWithCode:identifier:"
            ));
            server
                .write_all(&encode_dtx(req_ch.identifier, 1, 0, false, 3, &[], &[]))
                .await
                .unwrap();

            if replay {
                let replay_req = read_dtx_frame(&mut server).await.unwrap();
                assert!(replay_req.expects_reply);
                assert!(matches!(
                    replay_req.payload,
                    DtxPayload::MethodInvocation { ref selector, .. }
                        if selector == "replayLastRecordedSession"
                ));
                server
                    .write_all(&encode_dtx(
                        replay_req.identifier,
                        1,
                        replay_req.channel_code,
                        false,
                        3,
                        &[],
                        &[],
                    ))
                    .await
                    .unwrap();
            }

            let start_req = read_dtx_frame(&mut server).await.unwrap();
            assert!(!start_req.expects_reply);
            assert!(matches!(
                start_req.payload,
                DtxPayload::MethodInvocation { ref selector, .. }
                    if selector == "startMonitoring"
            ));

            let update_payload = archive_connection_update_with_nulls();
            server
                .write_all(&encode_dtx(
                    99,
                    0,
                    -start_req.channel_code,
                    false,
                    3,
                    &update_payload,
                    &[],
                ))
                .await
                .unwrap();

            let stop_req = read_dtx_frame(&mut server).await.unwrap();
            assert!(stop_req.expects_reply);
            assert!(matches!(
                stop_req.payload,
                DtxPayload::MethodInvocation { ref selector, .. }
                    if selector == "stopMonitoring"
            ));
            server
                .write_all(&encode_dtx(
                    stop_req.identifier,
                    1,
                    stop_req.channel_code,
                    false,
                    3,
                    &[],
                    &[],
                ))
                .await
                .unwrap();

            let event = client_task.await.unwrap();
            assert_eq!(
                event,
                NetworkMonitorEvent::ConnectionUpdate(ConnectionUpdateEvent {
                    rx_packets: 10,
                    rx_bytes: 2048,
                    tx_packets: 0,
                    tx_bytes: 0,
                    rx_dups: 0,
                    rx_ooo: 0,
                    tx_retx: 0,
                    min_rtt: 0,
                    avg_rtt: 0,
                    connection_serial: 0,
                    time: 0,
                })
            );
        }
    }

    #[tokio::test]
    async fn connect_with_config_tolerates_unsupported_replay_selector_error_like_ios27() {
        use tokio::io::AsyncWriteExt;

        use crate::services::dtx::{encode_dtx, read_dtx_frame};

        let (client_stream, mut server) = tokio::io::duplex(8192);
        let cfg = NetworkMonitorConfig {
            replay_last_recorded_session: true,
        };

        let client_task = tokio::spawn(async move {
            let mut client = NetworkMonitorClient::connect_with_config(client_stream, &cfg)
                .await
                .unwrap();
            let event = client.next_event().await.unwrap();
            client.stop().await.unwrap();
            event
        });

        let req_ch = read_dtx_frame(&mut server).await.unwrap();
        server
            .write_all(&encode_dtx(req_ch.identifier, 1, 0, false, 3, &[], &[]))
            .await
            .unwrap();

        // Simulate iOS 27.2.1 returning DTX MSG_ERROR (type 4) for unsupported replayLastRecordedSession
        let replay_req = read_dtx_frame(&mut server).await.unwrap();
        assert!(matches!(
            replay_req.payload,
            DtxPayload::MethodInvocation { ref selector, .. }
                if selector == "replayLastRecordedSession"
        ));
        let err_payload = crate::proto::nskeyedarchiver_encode::archive_string(
            "Unable to invoke -[DTNetworkingService replayLastRecordedSession] - it does not respond to the selector",
        );
        server
            .write_all(&encode_dtx(
                replay_req.identifier,
                1,
                replay_req.channel_code,
                false,
                4, // MSG_ERROR
                &err_payload,
                &[],
            ))
            .await
            .unwrap();

        // Client MUST proceed to startMonitoring and receive live updates
        let start_req = read_dtx_frame(&mut server).await.unwrap();
        assert!(matches!(
            start_req.payload,
            DtxPayload::MethodInvocation { ref selector, .. }
                if selector == "startMonitoring"
        ));
        let update_payload = archive_connection_update_with_nulls();
        server
            .write_all(&encode_dtx(
                101,
                0,
                -start_req.channel_code,
                false,
                3,
                &update_payload,
                &[],
            ))
            .await
            .unwrap();

        let stop_req = read_dtx_frame(&mut server).await.unwrap();
        server
            .write_all(&encode_dtx(
                stop_req.identifier,
                1,
                stop_req.channel_code,
                false,
                3,
                &[],
                &[],
            ))
            .await
            .unwrap();

        let event = client_task.await.unwrap();
        assert!(matches!(
            event,
            NetworkMonitorEvent::ConnectionUpdate(ConnectionUpdateEvent {
                rx_packets: 10,
                rx_bytes: 2048,
                tx_packets: 0,
                tx_bytes: 0,
                ..
            })
        ));
    }
}
