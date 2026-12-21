//! Device/service connection strategy for WebInspector callers.
//! Returns the connection guard, supplied client/stream and handshake state.

use super::tasks::control::Budget;
use anyhow::{Context, Result};
use ios_core::device::{ConnectOptions, ConnectedDevice, ServiceStream};
use ios_core::notificationproxy::NotificationProxyClient;
use ios_core::webinspector::{
    connect_and_start_with_retry, wait_for_disabled_notification, HandshakeRetryConfig,
    HandshakeRetryError, WebInspectorClient, WebInspectorError, HANDSHAKE_RETRY_INTERVAL,
    HANDSHAKE_RETRY_TIMEOUT, RSD_SERVICE_NAME, SERVICE_NAME, WEBINSPECTORD_DISABLED_NOTIFICATION,
};
use ios_core::TunMode;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::time::Instant;

const DISABLED_OBSERVER_CONNECT_CAP: Duration = Duration::from_secs(2);

/// A production connection retains its device/tunnel guard for the whole use
/// and arrives with its WebInspector startup handshake already completed (using
/// bounded consecutive-session retry). A synthetic test source supplies an
/// unstarted stream so lifecycle contract tests control startup deterministically.
pub(super) struct InspectorConnection {
    pub(super) device: Option<ConnectedDevice>,
    pub(super) client: WebInspectorClient<ServiceStream>,
    pub(super) started: bool,
}

impl InspectorConnection {
    #[cfg(test)]
    pub(super) fn from_stream(stream: ServiceStream) -> Self {
        Self {
            device: None,
            client: WebInspectorClient::new(stream),
            started: false,
        }
    }

    pub(super) async fn start_if_needed(&mut self, budget: Budget) -> Result<()> {
        if !self.started {
            let remaining = budget.cap(&mut self.client)?;
            self.client.start_preserving_errors(remaining).await?;
            self.started = true;
        }
        Ok(())
    }
}

pub(super) type ConnectionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<InspectorConnection>> + Send + 'a>>;

/// Rust-owned admission to a service stream. No HTTP/CLI input selects a source.
pub(super) trait InspectorSource: Send + Sync {
    fn connect<'a>(&'a self, udid: &'a str, timeout: Duration) -> ConnectionFuture<'a>;
}

pub(super) struct DeviceInspectorSource;

impl InspectorSource for DeviceInspectorSource {
    fn connect<'a>(&'a self, udid: &'a str, timeout: Duration) -> ConnectionFuture<'a> {
        Box::pin(async move {
            let (device, client, _) =
                connect_and_start_webinspector_with_timeout(udid, timeout).await?;
            Ok(InspectorConnection {
                device: Some(device),
                client,
                started: true,
            })
        })
    }
}

async fn connect_webinspector_device(udid: &str) -> Result<(ConnectedDevice, bool)> {
    let probe = ios_core::connect(
        udid,
        ConnectOptions {
            tun_mode: TunMode::Userspace,
            pair_record_path: None,
            skip_tunnel: true,
        },
    )
    .await?;
    let version = probe.product_version().await?;

    if version.major >= 17 {
        drop(probe);
        let device = ios_core::connect(
            udid,
            ConnectOptions {
                tun_mode: TunMode::Userspace,
                pair_record_path: None,
                skip_tunnel: false,
            },
        )
        .await?;
        return Ok((device, true));
    }

    Ok((probe, false))
}

async fn open_disabled_observer(
    device: &ConnectedDevice,
    uses_rsd: bool,
    remaining: Duration,
) -> Option<NotificationProxyClient<ServiceStream>> {
    let cap = remaining.min(DISABLED_OBSERVER_CONNECT_CAP);
    if cap.is_zero() {
        return None;
    }
    let deadline = Instant::now().checked_add(cap)?;
    let stream = tokio::time::timeout_at(deadline, async {
        if uses_rsd {
            device
                .connect_rsd_service(ios_core::notificationproxy::RSD_SERVICE_NAME)
                .await
        } else {
            device
                .connect_service(ios_core::notificationproxy::SERVICE_NAME)
                .await
        }
    })
    .await
    .ok()?
    .ok()?;
    let mut client = NotificationProxyClient::new(stream);
    tokio::time::timeout_at(
        deadline,
        client.observe(WEBINSPECTORD_DISABLED_NOTIFICATION),
    )
    .await
    .ok()?
    .ok()?;
    Some(client)
}

async fn expired_connection_timeout(deadline: Instant, timeout: Duration) -> anyhow::Error {
    let elapsed = tokio::time::timeout_at(deadline, std::future::pending::<()>())
        .await
        .expect_err("expired deadline cannot complete");
    anyhow::Error::new(elapsed).context(format!(
        "webinspector connection timed out after {timeout:?}"
    ))
}

/// Connect to a real iOS device and complete the WebInspector startup handshake
/// with bounded retry across iOS `webinspectord`'s ~10-second consecutive-session
/// cooldown gate.
pub(super) async fn connect_and_start_webinspector_with_timeout(
    udid: &str,
    timeout: Duration,
) -> Result<(ConnectedDevice, WebInspectorClient<ServiceStream>, bool)> {
    if timeout.is_zero() {
        return Err(
            anyhow::Error::new(WebInspectorError::Timeout(timeout)).context(format!(
                "webinspector connection timed out after {timeout:?}"
            )),
        );
    }
    let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
        crate::output::input_decision("--timeout is too large for the system clock")
    })?;

    let (device, uses_rsd) = tokio::time::timeout_at(deadline, connect_webinspector_device(udid))
        .await
        .with_context(|| format!("webinspector connection timed out after {timeout:?}"))??;

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(expired_connection_timeout(deadline, timeout).await);
    }

    let mut disabled_observer = open_disabled_observer(&device, uses_rsd, remaining).await;

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(expired_connection_timeout(deadline, timeout).await);
    }

    let config = HandshakeRetryConfig {
        timeout: remaining.min(HANDSHAKE_RETRY_TIMEOUT),
        retry_interval: HANDSHAKE_RETRY_INTERVAL,
        send_trailing_blank_frame: true,
    };

    let disabled_signal = async {
        match disabled_observer.as_mut() {
            Some(client) => wait_for_disabled_notification(client).await,
            None => std::future::pending::<()>().await,
        }
    };

    let client = connect_and_start_with_retry(
        config,
        |_attempt_remaining| async {
            if uses_rsd {
                device.connect_rsd_service(RSD_SERVICE_NAME).await
            } else {
                device.connect_service(SERVICE_NAME).await
            }
        },
        || async {
            device
                .lockdown_get_value(Some("TimeIntervalSince1970"))
                .await
                .is_ok()
        },
        disabled_signal,
    )
    .await
    .map_err(|error| match error {
        HandshakeRetryError::Connect(err) => anyhow::Error::new(err),
        HandshakeRetryError::WebInspector(err) => anyhow::Error::new(err),
    })?;

    drop(disabled_observer);
    Ok((device, client, uses_rsd))
}

#[cfg(test)]
mod tests {
    use super::super::bridge_tests::{envelope, read_frame, strings, write_frame};
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn inspector_connection_start_if_needed_runs_once_for_unstarted_and_skips_started() {
        let (stream, mut peer) = duplex(16 * 1024);
        let mut connection = InspectorConnection::from_stream(Box::new(stream));
        assert!(!connection.started);
        let budget = Budget::new(Duration::from_secs(2), "connection test").unwrap();

        let (result, ()) = tokio::join!(connection.start_if_needed(budget), async {
            let req = read_frame(&mut peer).await.unwrap().unwrap();
            assert_eq!(
                req["__selector"].as_string(),
                Some("_rpc_reportIdentifier:")
            );
            write_frame(
                &mut peer,
                envelope(
                    "_rpc_reportCurrentState:",
                    strings(&[(
                        "WIRAutomationAvailabilityKey",
                        "WIRAutomationAvailabilityAvailable",
                    )]),
                ),
            )
            .await
            .unwrap();
        });
        result.unwrap();
        assert!(connection.started);

        // Calling start_if_needed again must be a no-op without extra wire writes.
        connection.start_if_needed(budget).await.unwrap();
        drop(connection);
        let mut extra = Vec::new();
        peer.read_to_end(&mut extra).await.unwrap();
        assert!(extra.is_empty());
    }

    #[tokio::test]
    async fn real_device_handshake_retry_recovers_after_unexpected_eof_and_honors_disabled_proxy() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let config = HandshakeRetryConfig {
            timeout: Duration::from_secs(2),
            retry_interval: Duration::from_millis(15),
            send_trailing_blank_frame: true,
        };
        let client = connect_and_start_with_retry(
            config,
            move |_| {
                let n = attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let req = read_frame(&mut peer).await.unwrap().unwrap();
                        assert_eq!(
                            req["__selector"].as_string(),
                            Some("_rpc_reportIdentifier:")
                        );
                        // Trailing blank frame `" "` must be written immediately after.
                        let mut len = [0u8; 4];
                        peer.read_exact(&mut len).await.unwrap();
                        let mut blank = vec![0u8; u32::from_be_bytes(len) as usize];
                        peer.read_exact(&mut blank).await.unwrap();
                        let blank_val: plist::Value = plist::from_bytes(&blank).unwrap();
                        assert_eq!(blank_val.as_string(), Some(" "));
                        if n < 2 {
                            drop(peer);
                            return;
                        }
                        write_frame(
                            &mut peer,
                            envelope(
                                "_rpc_reportCurrentState:",
                                strings(&[(
                                    "WIRAutomationAvailabilityKey",
                                    "WIRAutomationAvailabilityAvailable",
                                )]),
                            ),
                        )
                        .await
                        .unwrap();
                        let _ = peer.read_u8().await;
                    });
                    Ok::<ServiceStream, std::io::Error>(Box::new(stream))
                }
            },
            || async { true },
            std::future::pending(),
        )
        .await
        .expect("retry must recover after initial UnexpectedEof refusals");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(client.is_usable());

        // Disabled notification via NotificationProxyClient aborts immediately.
        let (np_stream, mut np_peer) = duplex(4096);
        let mut np_client = NotificationProxyClient::new(np_stream);
        let np_task = tokio::spawn(async move {
            let mut len = [0u8; 4];
            np_peer.read_exact(&mut len).await.unwrap();
            let mut req = vec![0u8; u32::from_be_bytes(len) as usize];
            np_peer.read_exact(&mut req).await.unwrap();
            let msg = plist::Value::Dictionary(plist::Dictionary::from_iter([
                (
                    "Command".to_string(),
                    plist::Value::String("RelayNotification".to_string()),
                ),
                (
                    "Name".to_string(),
                    plist::Value::String(WEBINSPECTORD_DISABLED_NOTIFICATION.to_string()),
                ),
            ]));
            let mut body = Vec::new();
            plist::to_writer_xml(&mut body, &msg).unwrap();
            np_peer
                .write_all(&(body.len() as u32).to_be_bytes())
                .await
                .unwrap();
            np_peer.write_all(&body).await.unwrap();
            np_peer.flush().await.unwrap();
        });
        np_client
            .observe(WEBINSPECTORD_DISABLED_NOTIFICATION)
            .await
            .unwrap();
        let err = match connect_and_start_with_retry(
            HandshakeRetryConfig {
                timeout: Duration::from_secs(5),
                retry_interval: Duration::from_secs(2),
                send_trailing_blank_frame: false,
            },
            |_| async {
                let (stream, mut peer) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let _ = read_frame(&mut peer).await;
                    drop(peer);
                });
                Ok::<ServiceStream, std::io::Error>(Box::new(stream))
            },
            || async { true },
            wait_for_disabled_notification(&mut np_client),
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("disabled notification must abort handshake"),
        };
        np_task.await.unwrap();
        assert!(matches!(
            err,
            HandshakeRetryError::WebInspector(WebInspectorError::Disabled)
        ));
    }
}
