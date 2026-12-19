//! Complete foreground CLI start future, prepared before any Source work.
use std::{future::Future, io::Write, sync::Arc, time::Duration};

use anyhow::Result;
use ios_core::{ConnectOptions, ConnectedDevice, CoreError, TunnelHandle, TunnelOwner};

use super::{future_storage::PaidFuture, lifecycle, ownership, retirement, server};

pub(super) trait Device: Send {
    fn tunnel_handle(&self) -> Option<&Arc<TunnelHandle>>;
    fn server_address(&self) -> Option<&str>;
    fn rsd_port(&self) -> Option<u16>;
    fn userspace_port(&self) -> Option<u16>;
}
impl Device for ConnectedDevice {
    fn tunnel_handle(&self) -> Option<&Arc<TunnelHandle>> {
        ConnectedDevice::tunnel_handle(self)
    }
    fn server_address(&self) -> Option<&str> {
        ConnectedDevice::server_address(self)
    }
    fn rsd_port(&self) -> Option<u16> {
        ConnectedDevice::rsd_port(self)
    }
    fn userspace_port(&self) -> Option<u16> {
        ConnectedDevice::userspace_port(self)
    }
}

pub(super) trait Connector: Send + Sync {
    type Device: Device;

    fn connect<'a>(
        &'a self,
        udid: &'a str,
        options: ConnectOptions,
        owner: &'a dyn TunnelOwner,
    ) -> impl Future<Output = std::result::Result<Self::Device, CoreError>> + Send + 'a;
}

pub(super) struct NativeConnector;
impl Connector for NativeConnector {
    type Device = ConnectedDevice;

    fn connect<'a>(
        &'a self,
        udid: &'a str,
        options: ConnectOptions,
        owner: &'a dyn TunnelOwner,
    ) -> impl Future<Output = std::result::Result<Self::Device, CoreError>> + Send + 'a {
        ios_core::connect_with_owner(udid, options, owner)
    }
}

pub(super) trait Reporter: Send {
    fn ready(
        &self,
        udid: &str,
        mode: &str,
        script_mode: bool,
        device: &impl Device,
        server_address: &str,
        rsd_port: u16,
    ) -> std::io::Result<()>;
}

pub(super) struct NativeReporter;
impl Reporter for NativeReporter {
    fn ready(
        &self,
        udid: &str,
        mode: &str,
        script_mode: bool,
        device: &impl Device,
        server_address: &str,
        rsd_port: u16,
    ) -> std::io::Result<()> {
        if script_mode {
            crate::output::outln!("{server_address} {rsd_port}");
        } else {
            crate::output::outln!("Identifier: {udid}");
            crate::output::outln!("Mode: {mode}");
            crate::output::outln!("Protocol: tcp");
            crate::output::outln!("RSD Address: {server_address}");
            crate::output::outln!("RSD Port: {rsd_port}");
            if let Some(userspace_port) = device.userspace_port() {
                crate::output::outln!("Userspace Proxy: 127.0.0.1:{userspace_port}");
            }
            crate::output::outln!("Use the following connection option:");
            crate::output::outln!("--rsd {server_address} {rsd_port}");
        }
        std::io::stdout().flush()
    }
}

pub(super) struct FlaggingReporter<R> {
    inner: R,
    became_ready: Arc<std::sync::atomic::AtomicBool>,
}

impl<R> FlaggingReporter<R> {
    pub(super) fn new(inner: R, became_ready: Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            inner,
            became_ready,
        }
    }
}

impl<R: Reporter> Reporter for FlaggingReporter<R> {
    fn ready(
        &self,
        udid: &str,
        mode: &str,
        script_mode: bool,
        device: &impl Device,
        server_address: &str,
        rsd_port: u16,
    ) -> std::io::Result<()> {
        self.inner
            .ready(udid, mode, script_mode, device, server_address, rsd_port)?;
        self.became_ready
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

pub(super) const RECONNECT_BACKOFF_SECS: [u64; 3] = [1, 2, 5];

pub(super) fn reconnect_backoff_delay(attempt: usize) -> Duration {
    let index = attempt.min(RECONNECT_BACKOFF_SECS.len() - 1);
    Duration::from_secs(RECONNECT_BACKOFF_SECS[index])
}

pub(super) async fn wait_for_stop(
    mut rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return Ok(());
        }
    }
    Ok(())
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) async fn run_with_reconnect<F, Fut, S>(
    run_once: F,
    signal: S,
    on_retry: impl FnMut(usize, Duration, &anyhow::Error),
) -> Result<()>
where
    F: FnMut(tokio::sync::watch::Receiver<bool>, Arc<std::sync::atomic::AtomicBool>) -> Fut,
    Fut: Future<Output = Result<()>>,
    S: Future<Output = std::io::Result<()>> + Send + 'static,
{
    run_with_reconnect_using(run_once, signal, reconnect_backoff_delay, on_retry).await
}

pub(super) async fn run_with_reconnect_using<F, Fut, S>(
    mut run_once: F,
    signal: S,
    backoff_fn: impl Fn(usize) -> Duration,
    mut on_retry: impl FnMut(usize, Duration, &anyhow::Error),
) -> Result<()>
where
    F: FnMut(tokio::sync::watch::Receiver<bool>, Arc<std::sync::atomic::AtomicBool>) -> Fut,
    Fut: Future<Output = Result<()>>,
    S: Future<Output = std::io::Result<()>> + Send + 'static,
{
    use std::sync::atomic::{AtomicBool, Ordering};

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stopped = Arc::new(AtomicBool::new(false));
    let signal_error = Arc::new(std::sync::Mutex::new(None::<std::io::Error>));
    let task_stopped = stopped.clone();
    let task_error = signal_error.clone();
    let signal_task = tokio::spawn(async move {
        if let Err(err) = signal.await {
            let mut guard = task_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(err);
        }
        task_stopped.store(true, Ordering::SeqCst);
        let _ = stop_tx.send_replace(true);
    });
    let _abort_guard = AbortOnDrop(signal_task.abort_handle());

    let take_signal_result = || -> Result<()> {
        let mut guard = signal_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.take() {
            Some(err) => Err(err.into()),
            None => Ok(()),
        }
    };

    let became_ready = Arc::new(AtomicBool::new(false));
    let mut attempt = 0usize;
    loop {
        if stopped.load(Ordering::SeqCst) {
            return take_signal_result();
        }
        became_ready.store(false, Ordering::SeqCst);
        match run_once(stop_rx.clone(), became_ready.clone()).await {
            Ok(()) => return take_signal_result(),
            Err(err) => {
                if stopped.load(Ordering::SeqCst) {
                    return take_signal_result();
                }
                if err
                    .chain()
                    .any(|cause| cause.is::<ios_core::OperationCancelled>())
                {
                    return Err(err);
                }
                if became_ready.swap(false, Ordering::SeqCst) {
                    attempt = 0;
                }
                let delay = backoff_fn(attempt);
                on_retry(attempt, delay, &err);
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    biased;
                    _ = wait_for_stop(stop_rx.clone()) => return take_signal_result(),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

pub(super) struct Request<'a> {
    pub(super) udid: &'a str,
    pub(super) opts: ConnectOptions,
    pub(super) mode: &'static str,
    pub(super) script_mode: bool,
}

pub(super) fn prepare<'a, C, R, S>(
    native: retirement::RegistryOwner,
    request: Request<'a>,
    connector: C,
    reporter: R,
    signal: S,
) -> Result<PaidFuture<impl Future<Output = Result<()>> + 'a>>
where
    C: Connector + 'a,
    R: Reporter + 'a,
    S: Future<Output = std::io::Result<()>> + 'a,
{
    let bank = native.byte_bank();
    PaidFuture::new(
        run_admitted(native, request, connector, reporter, signal),
        &bank,
    )
}

async fn run_admitted<C, R, S>(
    native: retirement::RegistryOwner,
    request: Request<'_>,
    connector: C,
    reporter: R,
    signal: S,
) -> Result<()>
where
    C: Connector,
    R: Reporter,
    S: Future<Output = std::io::Result<()>>,
{
    let Request {
        udid,
        opts,
        mode,
        script_mode,
    } = request;
    let _owner = StandaloneOwner(native.clone());
    let ownership = ownership::Ownership::standalone(native.clone())?;
    let primary = async {
        let connect_timeout = Duration::from_secs(30);
        let device =
            tokio::time::timeout(connect_timeout, connector.connect(udid, opts, &ownership))
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "tunnel connect timed out after {}s — the device may not support \
                 CoreDevice tunneling or the handshake is blocked",
                        connect_timeout.as_secs()
                    )
                })??;
        let handle = device
            .tunnel_handle()
            .ok_or_else(|| lifecycle::cancelled().context("native tunnel handle missing"))?;
        let _lease = ownership.take_completed(handle)?;
        let server_address = device
            .server_address()
            .ok_or_else(|| anyhow::anyhow!("tunnel started without a server address"))?;
        let rsd_port = device
            .rsd_port()
            .ok_or_else(|| anyhow::anyhow!("tunnel started without an RSD port"))?;

        reporter.ready(udid, mode, script_mode, &device, server_address, rsd_port)?;

        wait_for_signal_or_disconnect(signal, handle).await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let clock = retirement::CleanupClock::new(server::CLEANUP_TIMEOUT);
    native.close_and_stop_all();
    drop(ownership);
    let cleanup = match clock {
        Ok(clock) => server::drain_native_terminal(&native, clock).await,
        Err(error) => Err(error),
    };
    match (primary, cleanup) {
        (Ok(()), cleanup) => cleanup,
        (Err(primary), Ok(())) => Err(primary),
        (Err(primary), Err(cleanup)) => Err(server::CleanupFailure { primary, cleanup }.into()),
    }
}

const TUNNEL_LIVENESS_INTERVAL: Duration = Duration::from_millis(250);

async fn wait_for_signal_or_disconnect<S>(signal: S, handle: &TunnelHandle) -> Result<()>
where
    S: Future<Output = std::io::Result<()>>,
{
    let mut liveness = tokio::time::interval(TUNNEL_LIVENESS_INTERVAL);
    liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(signal);
    loop {
        tokio::select! {
            biased;
            result = &mut signal => {
                result?;
                return Ok(());
            }
            _ = liveness.tick() => {
                if !handle.is_alive() {
                    return Err(anyhow::anyhow!("tunnel disconnected"));
                }
            }
        }
    }
}

struct StandaloneOwner(retirement::RegistryOwner);

impl Drop for StandaloneOwner {
    fn drop(&mut self) {
        self.0.close_and_stop_all();
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod disconnect_tests {
    use super::*;

    #[tokio::test]
    async fn wait_exits_promptly_when_tunnel_drops() {
        let (stream, peer) = tokio::io::duplex(1280);
        let runtime = ios_core::UserspaceTunDevice::start("fd00::2", "fd00::1", 1280, stream)
            .await
            .unwrap();
        let handle = TunnelHandle::new_userspace(
            "disconnect-test".into(),
            ios_core::TunnelInfo {
                server_address: "fd00::1".into(),
                server_rsd_port: 58783,
                client_address: "fd00::2".into(),
                client_mtu: 1280,
            },
            runtime,
        );
        drop(peer);
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_signal_or_disconnect(std::future::pending::<std::io::Result<()>>(), &handle),
        )
        .await
        .expect("disconnect monitor must not hang")
        .unwrap_err();
        assert_eq!(error.to_string(), "tunnel disconnected");
    }

    #[test]
    fn reconnect_backoff_schedule_is_bounded() {
        assert_eq!(reconnect_backoff_delay(0), Duration::from_secs(1));
        assert_eq!(reconnect_backoff_delay(1), Duration::from_secs(2));
        assert_eq!(reconnect_backoff_delay(2), Duration::from_secs(5));
        assert_eq!(reconnect_backoff_delay(10), Duration::from_secs(5));
    }

    #[tokio::test]
    async fn reconnect_retries_with_backoff_resets_after_ready_and_exits_on_signal() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(std::sync::Mutex::new(Vec::<(usize, Duration)>::new()));
        let (tx, rx) = tokio::sync::oneshot::channel::<std::io::Result<()>>();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));

        let attempts_cb = attempts.clone();
        let tx_cb = tx.clone();
        let recorded_cb = recorded.clone();
        run_with_reconnect_using(
            move |_stop_rx, became_ready| {
                let attempts_cb = attempts_cb.clone();
                let tx_cb = tx_cb.clone();
                async move {
                    let n = attempts_cb.fetch_add(1, Ordering::SeqCst);
                    match n {
                        0 | 1 => Err(anyhow::anyhow!("tunnel disconnected")),
                        2 => {
                            became_ready.store(true, Ordering::SeqCst);
                            Err(anyhow::anyhow!("tunnel disconnected"))
                        }
                        _ => {
                            if let Some(sender) = tx_cb.lock().unwrap().take() {
                                let _ = sender.send(Ok(()));
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Ok(())
                        }
                    }
                }
            },
            async move { rx.await.unwrap_or(Ok(())) },
            |attempt| Duration::from_millis((attempt as u64 + 1) * 5),
            move |attempt, delay, _err| {
                recorded_cb.lock().unwrap().push((attempt, delay));
            },
        )
        .await
        .unwrap();

        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        assert_eq!(
            *recorded.lock().unwrap(),
            vec![
                (0, Duration::from_millis(5)),
                (1, Duration::from_millis(10)),
                (0, Duration::from_millis(5)),
            ]
        );
    }

    #[tokio::test]
    async fn reconnect_cancels_during_backoff_sleep_and_propagates_operation_cancelled() {
        let (tx, rx) = tokio::sync::oneshot::channel::<std::io::Result<()>>();
        let task = tokio::spawn(async move {
            run_with_reconnect_using(
                |_stop, _ready| async { Err(anyhow::anyhow!("transient failure")) },
                async move { rx.await.unwrap_or(Ok(())) },
                |_| Duration::from_secs(60),
                |_, _, _| {},
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx.send(Ok(())).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("reconnect loop must cancel promptly during sleep")
            .unwrap()
            .unwrap();

        let err = run_with_reconnect_using(
            |_stop, _ready| async { Err(anyhow::Error::new(ios_core::OperationCancelled::new())) },
            std::future::pending::<std::io::Result<()>>(),
            |_| Duration::from_secs(1),
            |_, _, _| panic!("must not retry OperationCancelled"),
        )
        .await
        .unwrap_err();
        assert!(err
            .chain()
            .any(|cause| cause.is::<ios_core::OperationCancelled>()));
    }
}
