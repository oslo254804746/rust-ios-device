use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::services::dtx::codec::{DtxConnection, DtxError};
use crate::services::dtx::primitive_enc::archived_object;
use crate::services::dtx::shared::{DtxChannelHandle, SharedDtxConnection};
use crate::services::dtx::types::{DtxMessage, DtxPayload, NSObject};

#[derive(Debug, Clone, PartialEq)]
pub struct NotificationEvent {
    pub selector: String,
    pub payload: NSObject,
    pub channel_code: i32,
}

pub struct NotificationClient<S> {
    conn: DtxConnection<S>,
    channel_code: i32,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> NotificationClient<S> {
    pub async fn connect(stream: S) -> Result<Self, DtxError> {
        let mut conn = DtxConnection::new(stream);
        let channel_code = conn
            .request_channel(super::MOBILE_NOTIFICATIONS_SVC)
            .await?;

        conn.method_call(
            channel_code,
            "setApplicationStateNotificationsEnabled:",
            &[archived_object(
                crate::proto::nskeyedarchiver_encode::archive_bool(true),
            )],
        )
        .await?;
        conn.method_call(
            channel_code,
            "setMemoryNotificationsEnabled:",
            &[archived_object(
                crate::proto::nskeyedarchiver_encode::archive_bool(true),
            )],
        )
        .await?;

        Ok(Self { conn, channel_code })
    }

    pub async fn next_notification(&mut self) -> Result<NotificationEvent, DtxError> {
        loop {
            let msg = self.conn.recv().await?;
            if msg.expects_reply {
                self.conn.send_ack(&msg).await?;
            }
            if let Some(event) = parse_notification_message(&msg) {
                return Ok(event);
            }
        }
    }

    /// Disable application-state notifications on the open channel.
    pub async fn disable(&mut self) -> Result<(), DtxError> {
        self.conn
            .method_call(
                self.channel_code,
                "setApplicationStateNotificationsEnabled:",
                &[archived_object(
                    crate::proto::nskeyedarchiver_encode::archive_bool(false),
                )],
            )
            .await?;
        Ok(())
    }
}

/// Mobile notifications client sharing a multiplexed [`SharedDtxConnection`].
///
/// Subscribes to unsolicited channel-0 pushes before enabling notifications so
/// the initial burst of `applicationStateNotification:` events is never missed.
pub struct SharedNotificationClient {
    channel: DtxChannelHandle,
    channel_zero_rx: mpsc::Receiver<DtxMessage>,
}

impl SharedNotificationClient {
    pub async fn connect(conn: &SharedDtxConnection) -> Result<Self, DtxError> {
        let channel_zero_rx = conn.subscribe_channel_zero();
        let channel = conn
            .request_channel(super::MOBILE_NOTIFICATIONS_SVC)
            .await?;

        channel
            .method_call(
                "setApplicationStateNotificationsEnabled:",
                &[archived_object(
                    crate::proto::nskeyedarchiver_encode::archive_bool(true),
                )],
            )
            .await?;
        channel
            .method_call(
                "setMemoryNotificationsEnabled:",
                &[archived_object(
                    crate::proto::nskeyedarchiver_encode::archive_bool(true),
                )],
            )
            .await?;

        Ok(Self {
            channel,
            channel_zero_rx,
        })
    }

    pub fn channel_code(&self) -> i32 {
        self.channel.channel_code()
    }

    pub async fn next_notification(&mut self) -> Result<NotificationEvent, DtxError> {
        loop {
            tokio::select! {
                msg = self.channel_zero_rx.recv() => {
                    match msg {
                        Some(msg) => {
                            if let Some(event) = parse_notification_message(&msg) {
                                return Ok(event);
                            }
                        }
                        None => {
                            return Err(DtxError::Io(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "DTX shared connection closed while awaiting notification",
                            )));
                        }
                    }
                }
                msg = self.channel.recv() => {
                    let msg = msg?;
                    if msg.expects_reply {
                        self.channel.send_ack(&msg).await?;
                    }
                    if let Some(event) = parse_notification_message(&msg) {
                        return Ok(event);
                    }
                }
            }
        }
    }

    /// Disable application-state notifications on the shared channel.
    pub async fn disable(&mut self) -> Result<(), DtxError> {
        self.channel
            .method_call(
                "setApplicationStateNotificationsEnabled:",
                &[archived_object(
                    crate::proto::nskeyedarchiver_encode::archive_bool(false),
                )],
            )
            .await?;
        Ok(())
    }
}

fn parse_notification_message(msg: &DtxMessage) -> Option<NotificationEvent> {
    let (selector, args) = match &msg.payload {
        DtxPayload::MethodInvocation { selector, args } => (selector, args),
        _ => return None,
    };

    if selector != "applicationStateNotification:"
        && selector != "memoryNotification:"
        && selector != "memoryLevelNotification:"
    {
        return None;
    }

    let payload = args.first().cloned().unwrap_or(NSObject::Null);
    Some(NotificationEvent {
        selector: selector.clone(),
        payload,
        channel_code: msg.channel_code,
    })
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use tokio::io::{duplex, AsyncWriteExt};

    use super::*;
    use crate::services::dtx::codec::{encode_dtx, read_dtx_frame, MSG_METHOD_INVOCATION};
    use crate::services::dtx::primitive_enc::{encode_primitive_dict, PrimArg};

    const MSG_RESPONSE: u32 = 3;

    #[test]
    fn parses_application_state_notification_payload() {
        let msg = DtxMessage {
            identifier: 11,
            conversation_idx: 0,
            channel_code: 7,
            expects_reply: false,
            payload: DtxPayload::MethodInvocation {
                selector: "applicationStateNotification:".into(),
                args: vec![NSObject::Dict(IndexMap::from_iter([
                    (
                        "ApplicationBundleIdentifier".into(),
                        NSObject::String("com.apple.Preferences".into()),
                    ),
                    ("State".into(), NSObject::Int(8)),
                ]))],
            },
        };

        let event = parse_notification_message(&msg).expect("notification");
        assert_eq!(event.selector, "applicationStateNotification:");
        assert_eq!(event.channel_code, 7);
        match event.payload {
            NSObject::Dict(payload) => {
                assert_eq!(
                    payload.get("ApplicationBundleIdentifier"),
                    Some(&NSObject::String("com.apple.Preferences".into()))
                );
                assert_eq!(payload.get("State"), Some(&NSObject::Int(8)));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn parses_memory_level_notification_payload() {
        let msg = DtxMessage {
            identifier: 13,
            conversation_idx: 0,
            channel_code: 0,
            expects_reply: false,
            payload: DtxPayload::MethodInvocation {
                selector: "memoryLevelNotification:".into(),
                args: vec![NSObject::Dict(IndexMap::from_iter([(
                    "code".into(),
                    NSObject::Int(2),
                )]))],
            },
        };

        let event = parse_notification_message(&msg).expect("memoryLevelNotification");
        assert_eq!(event.selector, "memoryLevelNotification:");
        assert_eq!(event.channel_code, 0);
        assert_eq!(
            event.payload,
            NSObject::Dict(IndexMap::from_iter([("code".into(), NSObject::Int(2))]))
        );
    }

    #[test]
    fn ignores_non_notification_messages() {
        let msg = DtxMessage {
            identifier: 12,
            conversation_idx: 0,
            channel_code: 3,
            expects_reply: false,
            payload: DtxPayload::MethodInvocation {
                selector: "runningProcesses".into(),
                args: vec![],
            },
        };

        assert!(parse_notification_message(&msg).is_none());
    }

    #[tokio::test]
    async fn notification_client_disable_sends_false() {
        let (client_stream, mut server) = duplex(8192);
        let task = tokio::spawn(async move {
            let mut client = NotificationClient::connect(client_stream).await.unwrap();
            client.disable().await.unwrap();
        });

        let req_ch = read_dtx_frame(&mut server).await.unwrap();
        server
            .write_all(&encode_dtx(
                req_ch.identifier,
                1,
                0,
                false,
                MSG_RESPONSE,
                &[],
                &[],
            ))
            .await
            .unwrap();

        let enable_app = read_dtx_frame(&mut server).await.unwrap();
        server
            .write_all(&encode_dtx(
                enable_app.identifier,
                1,
                enable_app.channel_code,
                false,
                MSG_RESPONSE,
                &[],
                &[],
            ))
            .await
            .unwrap();

        let enable_mem = read_dtx_frame(&mut server).await.unwrap();
        server
            .write_all(&encode_dtx(
                enable_mem.identifier,
                1,
                enable_mem.channel_code,
                false,
                MSG_RESPONSE,
                &[],
                &[],
            ))
            .await
            .unwrap();

        let disable_app = read_dtx_frame(&mut server).await.unwrap();
        match disable_app.payload {
            DtxPayload::MethodInvocation { selector, args } => {
                assert_eq!(selector, "setApplicationStateNotificationsEnabled:");
                assert_eq!(args, vec![NSObject::Bool(false)]);
            }
            other => panic!("unexpected disable payload: {other:?}"),
        }
        server
            .write_all(&encode_dtx(
                disable_app.identifier,
                1,
                disable_app.channel_code,
                false,
                MSG_RESPONSE,
                &[],
                &[],
            ))
            .await
            .unwrap();

        task.await.unwrap();
    }

    #[tokio::test]
    async fn shared_notification_client_receives_channel_zero_and_disables() {
        let (client_stream, mut server) = duplex(8192);
        let shared = SharedDtxConnection::new(client_stream);

        let server_task = tokio::spawn(async move {
            let req_ch = read_dtx_frame(&mut server).await.unwrap();
            server
                .write_all(&encode_dtx(
                    req_ch.identifier,
                    1,
                    0,
                    false,
                    MSG_RESPONSE,
                    &[],
                    &[],
                ))
                .await
                .unwrap();

            let enable_app = read_dtx_frame(&mut server).await.unwrap();
            // Emit unsolicited channel-0 notification before enable_mem finishes to prove
            // subscription happens before enabling.
            let sel =
                crate::proto::nskeyedarchiver_encode::archive_string("memoryLevelNotification:");
            let aux = encode_primitive_dict(&[PrimArg::Int32(2)]);
            server
                .write_all(&encode_dtx(
                    500,
                    0,
                    0,
                    false,
                    MSG_METHOD_INVOCATION,
                    &sel,
                    &aux,
                ))
                .await
                .unwrap();
            server
                .write_all(&encode_dtx(
                    enable_app.identifier,
                    1,
                    enable_app.channel_code,
                    false,
                    MSG_RESPONSE,
                    &[],
                    &[],
                ))
                .await
                .unwrap();

            let enable_mem = read_dtx_frame(&mut server).await.unwrap();
            server
                .write_all(&encode_dtx(
                    enable_mem.identifier,
                    1,
                    enable_mem.channel_code,
                    false,
                    MSG_RESPONSE,
                    &[],
                    &[],
                ))
                .await
                .unwrap();

            let disable = read_dtx_frame(&mut server).await.unwrap();
            match disable.payload {
                DtxPayload::MethodInvocation { selector, args } => {
                    assert_eq!(selector, "setApplicationStateNotificationsEnabled:");
                    assert_eq!(args, vec![NSObject::Bool(false)]);
                }
                other => panic!("unexpected disable payload: {other:?}"),
            }
            server
                .write_all(&encode_dtx(
                    disable.identifier,
                    1,
                    disable.channel_code,
                    false,
                    MSG_RESPONSE,
                    &[],
                    &[],
                ))
                .await
                .unwrap();
        });

        let mut client = SharedNotificationClient::connect(&shared).await.unwrap();
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.next_notification(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(event.selector, "memoryLevelNotification:");
        assert_eq!(event.channel_code, 0);
        assert_eq!(event.payload, NSObject::Int(2));

        client.disable().await.unwrap();
        server_task.await.unwrap();
    }
}
