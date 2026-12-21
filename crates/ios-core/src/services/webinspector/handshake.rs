//! Bounded WebInspector startup handshake retry for iOS consecutive-session cooldown gates.
//!
//! On iOS 18+ / iOS 27.x, `webinspectord` enforces a ~10-second gate between
//! consecutive sessions and refuses early attempts by closing the connection
//! abruptly (`UnexpectedEof`, `ConnectionReset`, `BrokenPipe`, or dropping the
//! check-in / initial `_rpc_reportIdentifier:` exchange). This module retries
//! opening a fresh stream and completing the initial handshake within one total
//! deadline while stopping immediately on cancellation, non-retryable errors,
//! device disconnect, or the device's `com.apple.webinspectord.disabled`
//! notification.

use std::{future::Future, io::ErrorKind, pin::Pin, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::Instant,
};

use super::{
    client::lifecycle::{checked_deadline, Deadline},
    native_timeout, WebInspectorClient, WebInspectorError,
};

/// Darwin notification posted by `webinspectord` when Web Inspector is disabled
/// in device Settings.
pub const WEBINSPECTORD_DISABLED_NOTIFICATION: &str = "com.apple.webinspectord.disabled";

/// Maximum duration to retry refused WebInspector handshakes (mirrors
/// upstream `pymobiledevice3` `HANDSHAKE_RETRY_TIMEOUT`).
pub const HANDSHAKE_RETRY_TIMEOUT: Duration = Duration::from_secs(20);

/// Backoff between consecutive WebInspector handshake retry attempts.
pub const HANDSHAKE_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Configuration for [`connect_and_start_with_retry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeRetryConfig {
    /// Total budget across all connection and handshake attempts.
    pub timeout: Duration,
    /// Backoff between retryable handshake refusals.
    pub retry_interval: Duration,
    /// Whether to enable the trailing `" "` plist frame required on real
    /// `webinspectord` lockdown/RSD connections.
    pub send_trailing_blank_frame: bool,
}

impl Default for HandshakeRetryConfig {
    fn default() -> Self {
        Self {
            timeout: HANDSHAKE_RETRY_TIMEOUT,
            retry_interval: HANDSHAKE_RETRY_INTERVAL,
            send_trailing_blank_frame: true,
        }
    }
}

/// Failure returned by [`connect_and_start_with_retry`], retaining the exact
/// underlying connect or WebInspector error without flattening sources.
#[derive(thiserror::Error)]
pub enum HandshakeRetryError<E> {
    #[error("{0}")]
    Connect(#[source] E),
    #[error("{0}")]
    WebInspector(#[from] WebInspectorError),
}

impl<E: std::error::Error + 'static> std::fmt::Debug for HandshakeRetryError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Connect(_) => "HandshakeRetryError::Connect",
            Self::WebInspector(_) => "HandshakeRetryError::WebInspector",
        };
        f.debug_struct(name)
            .field("diagnostic", &crate::redaction::diagnostic_error(self))
            .finish_non_exhaustive()
    }
}

/// Returns `true` when `error` represents an abrupt connection termination
/// during the WebInspector `_rpc_reportIdentifier:` handshake that should be
/// retried with a fresh stream.
pub fn is_retryable_handshake_error(error: &(dyn std::error::Error + 'static)) -> bool {
    classify_retryable_error(error, false)
}

fn is_retryable_connect_error(error: &(dyn std::error::Error + 'static)) -> bool {
    classify_retryable_error(error, true)
}

fn classify_retryable_error(
    error: &(dyn std::error::Error + 'static),
    allow_connect_refused_or_subtimeout: bool,
) -> bool {
    let mut found_retryable_io = false;
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(error);
    for _ in 0..32 {
        let Some(current) = next else { break };
        if current.is::<crate::OperationCancelled>() {
            return false;
        }
        if let Some(wi) = current.downcast_ref::<WebInspectorError>() {
            if wi.timeout_duration().is_some() {
                return false;
            }
            if !matches!(wi, WebInspectorError::Io(_)) {
                return false;
            }
        }
        if let Some(io_err) = current.downcast_ref::<std::io::Error>() {
            let retryable_kind = matches!(
                io_err.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionAborted
            ) || (allow_connect_refused_or_subtimeout
                && matches!(
                    io_err.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::TimedOut
                ));
            if retryable_kind {
                found_retryable_io = true;
            }
        }
        next = current.source();
    }
    found_retryable_io
}

enum AttemptOutcome<T> {
    Ready(T),
    Disabled,
    TimedOut(tokio::time::error::Elapsed),
}

async fn race_attempt<T, Disabled>(
    operation: impl Future<Output = T>,
    disabled: &mut Pin<&mut Disabled>,
    deadline: Deadline,
) -> AttemptOutcome<T>
where
    Disabled: Future<Output = ()>,
{
    let mut operation = Box::pin(operation);
    let guarded = std::future::poll_fn(|cx| {
        if Instant::now() >= deadline.instant {
            std::task::Poll::Pending
        } else {
            operation.as_mut().poll(cx)
        }
    });
    tokio::select! {
        biased;
        _ = disabled.as_mut() => AttemptOutcome::Disabled,
        elapsed = tokio::time::timeout_at(deadline.instant, std::future::pending::<()>()) => {
            AttemptOutcome::TimedOut(elapsed.expect_err("pending deadline cannot complete"))
        }
        result = guarded => AttemptOutcome::Ready(result),
    }
}

async fn check_device_answers<E, Alive, AliveFut, Disabled>(
    device_answers: &mut Alive,
    disabled: &mut Pin<&mut Disabled>,
    deadline: Deadline,
) -> Result<bool, HandshakeRetryError<E>>
where
    Alive: FnMut() -> AliveFut,
    AliveFut: Future<Output = bool>,
    Disabled: Future<Output = ()>,
{
    match race_attempt(device_answers(), disabled, deadline).await {
        AttemptOutcome::Disabled => Err(WebInspectorError::Disabled.into()),
        AttemptOutcome::TimedOut(elapsed) => {
            Err(native_timeout(deadline.budget, "start WebInspector handshake", elapsed).into())
        }
        AttemptOutcome::Ready(answers) => Ok(answers),
    }
}

async fn wait_retry_backoff<E, Disabled>(
    retry_interval: Duration,
    disabled: &mut Pin<&mut Disabled>,
    deadline: Deadline,
) -> Result<(), HandshakeRetryError<E>>
where
    Disabled: Future<Output = ()>,
{
    if retry_interval.is_zero() {
        tokio::task::yield_now().await;
    }
    match race_attempt(tokio::time::sleep(retry_interval), disabled, deadline).await {
        AttemptOutcome::Disabled => Err(WebInspectorError::Disabled.into()),
        AttemptOutcome::TimedOut(elapsed) => {
            Err(native_timeout(deadline.budget, "start WebInspector handshake", elapsed).into())
        }
        AttemptOutcome::Ready(()) => Ok(()),
    }
}

async fn expire_or_disabled<E, Disabled>(
    disabled: &mut Pin<&mut Disabled>,
    deadline: Deadline,
) -> HandshakeRetryError<E>
where
    Disabled: Future<Output = ()>,
{
    tokio::select! {
        biased;
        _ = disabled.as_mut() => WebInspectorError::Disabled.into(),
        elapsed = tokio::time::timeout_at(deadline.instant, std::future::pending::<()>()) => {
            native_timeout(
                deadline.budget,
                "start WebInspector handshake",
                elapsed.expect_err("pending deadline cannot complete"),
            )
            .into()
        }
    }
}

/// Open a WebInspector stream and complete the `_rpc_reportIdentifier:` /
/// `_rpc_reportCurrentState:` startup handshake with bounded retries on
/// connection-termination refusals.
///
/// - Reconnects via `open_stream` and retries on `UnexpectedEof`,
///   `ConnectionReset`, `BrokenPipe`, or `ConnectionAborted` (plus
///   `ConnectionRefused` / sub-attempt `TimedOut` from `open_stream`).
/// - Stops immediately with [`WebInspectorError::Disabled`] when
///   `disabled_signal` resolves (e.g. from `com.apple.webinspectord.disabled`).
/// - Stops immediately without retry when `device_answers` returns `false`
///   (preserving the disconnect error) or on non-retryable errors.
/// - Cancels cleanly when dropped by the caller and strictly honors
///   `config.timeout`.
pub async fn connect_and_start_with_retry<S, E, Open, OpenFut, Alive, AliveFut, Disabled>(
    config: HandshakeRetryConfig,
    mut open_stream: Open,
    mut device_answers: Alive,
    disabled_signal: Disabled,
) -> Result<WebInspectorClient<S>, HandshakeRetryError<E>>
where
    S: AsyncRead + AsyncWrite + Unpin,
    E: std::error::Error + Send + Sync + 'static,
    Open: FnMut(Duration) -> OpenFut,
    OpenFut: Future<Output = Result<S, E>>,
    Alive: FnMut() -> AliveFut,
    AliveFut: Future<Output = bool>,
    Disabled: Future<Output = ()>,
{
    let deadline = checked_deadline(config.timeout)?;
    tokio::pin!(disabled_signal);

    loop {
        let remaining = deadline.instant.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(expire_or_disabled(&mut disabled_signal, deadline).await);
        }

        let stream = match race_attempt(open_stream(remaining), &mut disabled_signal, deadline)
            .await
        {
            AttemptOutcome::Disabled => return Err(WebInspectorError::Disabled.into()),
            AttemptOutcome::TimedOut(elapsed) => {
                return Err(native_timeout(
                    deadline.budget,
                    "start WebInspector handshake",
                    elapsed,
                )
                .into());
            }
            AttemptOutcome::Ready(Ok(stream)) => stream,
            AttemptOutcome::Ready(Err(error)) => {
                if !is_retryable_connect_error(&error) {
                    return Err(HandshakeRetryError::Connect(error));
                }
                if !check_device_answers(&mut device_answers, &mut disabled_signal, deadline)
                    .await?
                {
                    return Err(HandshakeRetryError::Connect(error));
                }
                tracing::debug!(
                    error = %crate::redaction::diagnostic_error(&error),
                    "webinspectord refused connection during open; retrying handshake"
                );
                wait_retry_backoff(config.retry_interval, &mut disabled_signal, deadline).await?;
                continue;
            }
        };

        let mut client = WebInspectorClient::new(stream);
        client.set_send_trailing_blank_frame(config.send_trailing_blank_frame);

        let remaining = deadline.instant.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(client);
            return Err(expire_or_disabled(&mut disabled_signal, deadline).await);
        }

        match race_attempt(
            client.start_preserving_errors(remaining),
            &mut disabled_signal,
            deadline,
        )
        .await
        {
            AttemptOutcome::Disabled => return Err(WebInspectorError::Disabled.into()),
            AttemptOutcome::TimedOut(elapsed) => {
                return Err(native_timeout(
                    deadline.budget,
                    "start WebInspector handshake",
                    elapsed,
                )
                .into());
            }
            AttemptOutcome::Ready(Ok(())) => return Ok(client),
            AttemptOutcome::Ready(Err(error)) => {
                drop(client);
                if !is_retryable_handshake_error(&error) {
                    return Err(error.into());
                }
                if !check_device_answers(&mut device_answers, &mut disabled_signal, deadline)
                    .await?
                {
                    return Err(error.into());
                }
                tracing::debug!(
                    error = %crate::redaction::diagnostic_error(&error),
                    "webinspectord closed handshake session; retrying"
                );
                wait_retry_backoff(config.retry_interval, &mut disabled_signal, deadline).await?;
            }
        }
    }
}

/// Wait until `client` relays [`WEBINSPECTORD_DISABLED_NOTIFICATION`].
///
/// If the proxy stream closes or returns an error before that notification
/// arrives, this future pends indefinitely so the handshake retry loop is
/// never falsely aborted with [`WebInspectorError::Disabled`].
#[cfg(feature = "notificationproxy")]
pub async fn wait_for_disabled_notification<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut crate::notificationproxy::NotificationProxyClient<S>,
) {
    use crate::notificationproxy::NotificationEvent;

    if client
        .observe(WEBINSPECTORD_DISABLED_NOTIFICATION)
        .await
        .is_err()
    {
        std::future::pending::<()>().await;
        return;
    }
    loop {
        match client.recv_event().await {
            Ok(NotificationEvent::Notification(name))
                if name == WEBINSPECTORD_DISABLED_NOTIFICATION =>
            {
                return;
            }
            Ok(NotificationEvent::Notification(_)) => {}
            Ok(NotificationEvent::ProxyDeath) | Err(_) => {
                std::future::pending::<()>().await;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::webinspector::wire::{recv_plist, send_plist};
    use crate::services::webinspector::AutomationAvailability;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};

    fn current_state_frame() -> plist::Value {
        plist::Value::Dictionary(plist::Dictionary::from_iter([
            (
                "__selector".to_string(),
                plist::Value::String("_rpc_reportCurrentState:".to_string()),
            ),
            (
                "__argument".to_string(),
                plist::Value::Dictionary(plist::Dictionary::from_iter([(
                    "WIRAutomationAvailabilityKey".to_string(),
                    plist::Value::String("WIRAutomationAvailabilityAvailable".to_string()),
                )])),
            ),
        ]))
    }

    async fn read_blank_frame(peer: &mut DuplexStream) {
        let mut len_buf = [0u8; 4];
        peer.read_exact(&mut len_buf).await.unwrap();
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut payload = vec![0u8; len];
        peer.read_exact(&mut payload).await.unwrap();
        let value: plist::Value = plist::from_bytes(&payload).unwrap();
        assert_eq!(value.as_string(), Some(" "));
    }

    #[tokio::test]
    async fn handshake_retry_succeeds_after_unexpected_eof_and_connect_reset() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let alive_checks = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let alive_ref = Arc::clone(&alive_checks);

        let config = HandshakeRetryConfig {
            timeout: Duration::from_secs(2),
            retry_interval: Duration::from_millis(15),
            send_trailing_blank_frame: true,
        };

        let client = connect_and_start_with_retry(
            config,
            move |_remaining| {
                let n = attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        // First open fails immediately with ConnectionReset.
                        return Err(std::io::Error::new(
                            ErrorKind::ConnectionReset,
                            "simulated cooldown reset",
                        ));
                    }
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let report = recv_plist(&mut peer).await.unwrap();
                        assert_eq!(
                            report.get("__selector").and_then(plist::Value::as_string),
                            Some("_rpc_reportIdentifier:")
                        );
                        read_blank_frame(&mut peer).await;
                        if n == 1 {
                            // Second attempt closes abruptly after _rpc_reportIdentifier: (UnexpectedEof).
                            drop(peer);
                            return;
                        }
                        // Third attempt succeeds with _rpc_reportCurrentState:.
                        send_plist(&mut peer, &current_state_frame()).await.unwrap();
                        let _ = peer.read_u8().await;
                    });
                    Ok(stream)
                }
            },
            move || {
                alive_ref.fetch_add(1, Ordering::SeqCst);
                async { true }
            },
            std::future::pending(),
        )
        .await
        .expect("third handshake attempt must succeed");

        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(alive_checks.load(Ordering::SeqCst), 2);
        assert!(client.is_usable());
        assert_eq!(
            client.automation_availability(),
            Some(AutomationAvailability::Available)
        );
    }

    #[tokio::test]
    async fn handshake_retry_stops_immediately_on_disabled_signal() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let notify = Arc::new(tokio::sync::Notify::new());
        let notify_tx = Arc::clone(&notify);

        let config = HandshakeRetryConfig {
            timeout: Duration::from_secs(10),
            retry_interval: Duration::from_secs(5),
            send_trailing_blank_frame: false,
        };

        let started = Instant::now();
        let error = connect_and_start_with_retry(
            config,
            move |_remaining| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                let notify_tx = Arc::clone(&notify_tx);
                async move {
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let _ = recv_plist(&mut peer).await;
                        notify_tx.notify_one();
                        drop(peer);
                    });
                    Ok::<_, std::io::Error>(stream)
                }
            },
            || async { true },
            async move {
                notify.notified().await;
            },
        )
        .await
        .expect_err("disabled signal must terminate handshake retry");

        assert!(matches!(
            error,
            HandshakeRetryError::WebInspector(WebInspectorError::Disabled)
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must not wait for backoff or deadline once disabled fires"
        );
    }

    #[tokio::test]
    async fn handshake_retry_stops_when_budget_exhausted_and_preserves_elapsed() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);

        let config = HandshakeRetryConfig {
            timeout: Duration::from_millis(90),
            retry_interval: Duration::from_millis(30),
            send_trailing_blank_frame: false,
        };

        let error = connect_and_start_with_retry(
            config,
            move |_remaining| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let _ = recv_plist(&mut peer).await;
                        drop(peer);
                    });
                    Ok::<_, std::io::Error>(stream)
                }
            },
            || async { true },
            std::future::pending(),
        )
        .await
        .expect_err("persistent UnexpectedEof must stop when budget expires");

        assert!(attempts.load(Ordering::SeqCst) >= 2);
        assert_eq!(crate::classify_error(&error), crate::ErrorClass::Timeout);
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
        assert!(matches!(
            &error,
            HandshakeRetryError::WebInspector(wi) if wi.timeout_duration() == Some(config.timeout)
        ));
    }

    #[tokio::test]
    async fn handshake_retry_stops_without_retry_on_cancellation() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let first_closed = Arc::new(tokio::sync::Notify::new());
        let first_closed_tx = Arc::clone(&first_closed);
        let cancelled = Arc::new(AtomicBool::new(false));

        let config = HandshakeRetryConfig {
            timeout: Duration::from_secs(10),
            retry_interval: Duration::from_secs(5),
            send_trailing_blank_frame: false,
        };

        let op = connect_and_start_with_retry(
            config,
            move |_remaining| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                let first_closed_tx = Arc::clone(&first_closed_tx);
                async move {
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let _ = recv_plist(&mut peer).await;
                        drop(peer);
                        first_closed_tx.notify_one();
                    });
                    Ok::<_, std::io::Error>(stream)
                }
            },
            || async { true },
            std::future::pending(),
        );
        tokio::pin!(op);
        tokio::select! {
            _ = first_closed.notified() => {
                // Yield once so retry enters backoff sleep, then cancel by dropping op.
                tokio::time::sleep(Duration::from_millis(15)).await;
                cancelled.store(true, Ordering::SeqCst);
            }
            _ = &mut op => panic!("handshake should be waiting in backoff"),
        }
        assert!(cancelled.load(Ordering::SeqCst));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn handshake_retry_does_not_retry_non_retryable_or_disconnected_device() {
        // Non-retryable open_stream error (PermissionDenied) fails on attempt 1.
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let config = HandshakeRetryConfig {
            timeout: Duration::from_secs(2),
            retry_interval: Duration::from_millis(10),
            send_trailing_blank_frame: false,
        };
        let err = connect_and_start_with_retry::<DuplexStream, _, _, _, _, _, _>(
            config,
            move |_| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async { Err(std::io::Error::from(ErrorKind::PermissionDenied)) }
            },
            || async { true },
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            crate::classify_error(&err),
            crate::ErrorClass::PermissionDenied
        );

        // Non-retryable plist decode failure fails on attempt 1.
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let err = connect_and_start_with_retry(
            config,
            move |_| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let _ = recv_plist(&mut peer).await;
                        let _ = peer.write_all(&5u32.to_be_bytes()).await;
                        let _ = peer.write_all(b"wrong").await;
                    });
                    Ok::<_, std::io::Error>(stream)
                }
            },
            || async { true },
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            err,
            HandshakeRetryError::WebInspector(WebInspectorError::Plist(_))
        ));

        // Disconnected device (device_answers == false) preserves UnexpectedEof without retrying.
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_ref = Arc::clone(&attempts);
        let err = connect_and_start_with_retry(
            config,
            move |_| {
                attempts_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    let (stream, mut peer) = duplex(16 * 1024);
                    tokio::spawn(async move {
                        let _ = recv_plist(&mut peer).await;
                        drop(peer);
                    });
                    Ok::<_, std::io::Error>(stream)
                }
            },
            || async { false },
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            err,
            HandshakeRetryError::WebInspector(WebInspectorError::Io(ref io))
                if io.kind() == ErrorKind::UnexpectedEof
        ));
    }

    #[tokio::test]
    async fn handshake_retry_rejects_zero_and_overflow_budgets_before_open() {
        for budget in [Duration::ZERO, Duration::MAX] {
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_ref = Arc::clone(&attempts);
            let config = HandshakeRetryConfig {
                timeout: budget,
                retry_interval: Duration::from_millis(10),
                send_trailing_blank_frame: false,
            };
            let err = connect_and_start_with_retry::<DuplexStream, std::io::Error, _, _, _, _, _>(
                config,
                move |_| {
                    attempts_ref.fetch_add(1, Ordering::SeqCst);
                    async { Ok(duplex(64).0) }
                },
                || async { true },
                std::future::pending(),
            )
            .await
            .unwrap_err();
            assert_eq!(attempts.load(Ordering::SeqCst), 0);
            assert_eq!(
                crate::classify_error(&err),
                if budget.is_zero() {
                    crate::ErrorClass::Timeout
                } else {
                    crate::ErrorClass::InvalidInput
                }
            );
        }
    }

    #[cfg(feature = "notificationproxy")]
    #[tokio::test]
    async fn handshake_retry_aborts_immediately_on_notification_proxy_disabled_event() {
        use crate::notificationproxy::NotificationProxyClient;

        let (np_stream, mut np_peer) = duplex(4096);
        let mut np_client = NotificationProxyClient::new(np_stream);

        let peer_task = tokio::spawn(async move {
            // Read ObserveNotification request.
            let mut len_buf = [0u8; 4];
            np_peer.read_exact(&mut len_buf).await.unwrap();
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut req_buf = vec![0u8; len];
            np_peer.read_exact(&mut req_buf).await.unwrap();
            let req: plist::Dictionary = plist::from_bytes(&req_buf).unwrap();
            assert_eq!(
                req.get("Command").and_then(plist::Value::as_string),
                Some("ObserveNotification")
            );
            assert_eq!(
                req.get("Name").and_then(plist::Value::as_string),
                Some(WEBINSPECTORD_DISABLED_NOTIFICATION)
            );

            // Send an unrelated notification first, then the disabled notification.
            for name in [
                "com.apple.unrelated.event",
                WEBINSPECTORD_DISABLED_NOTIFICATION,
            ] {
                let msg = plist::Value::Dictionary(plist::Dictionary::from_iter([
                    (
                        "Command".to_string(),
                        plist::Value::String("RelayNotification".to_string()),
                    ),
                    ("Name".to_string(), plist::Value::String(name.to_string())),
                ]));
                let mut body = Vec::new();
                plist::to_writer_xml(&mut body, &msg).unwrap();
                np_peer
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .await
                    .unwrap();
                np_peer.write_all(&body).await.unwrap();
                np_peer.flush().await.unwrap();
            }
        });

        np_client
            .observe(WEBINSPECTORD_DISABLED_NOTIFICATION)
            .await
            .unwrap();

        let config = HandshakeRetryConfig {
            timeout: Duration::from_secs(10),
            retry_interval: Duration::from_secs(5),
            send_trailing_blank_frame: false,
        };
        let started = Instant::now();
        let err = connect_and_start_with_retry(
            config,
            |_| async {
                let (stream, mut peer) = duplex(16 * 1024);
                tokio::spawn(async move {
                    let _ = recv_plist(&mut peer).await;
                    // Hold open until disabled notification aborts the handshake.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
                Ok::<_, std::io::Error>(stream)
            },
            || async { true },
            wait_for_disabled_notification(&mut np_client),
        )
        .await
        .expect_err("disabled notification must abort handshake");

        peer_task.await.unwrap();
        assert!(matches!(
            err,
            HandshakeRetryError::WebInspector(WebInspectorError::Disabled)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
