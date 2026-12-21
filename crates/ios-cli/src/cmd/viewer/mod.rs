//! Bounded screenshot viewer, RFB transport and text pasteboard adapters.
pub mod clipboard;
mod device;
mod media;
#[cfg(test)]
pub mod tests;
pub mod vnc;
pub mod web;

use crate::access::{
    loopback_address, AccessControl, HttpBoundaryArgs, Permission, Principal, ServerAccessArgs,
};
use anyhow::{anyhow, Context, Result};
use clap::{Args, Subcommand};
use device::{DeviceInput, CLEANUP_TIMEOUT, OPERATION_TIMEOUT};
use std::{path::PathBuf, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
};
use vnc::{VncServerState, VncSession};
use web::{create_viewer_router, DeviceCommand, DeviceRequest, WebViewerState};

#[derive(Args)]
pub struct ViewerCmd {
    #[command(subcommand)]
    pub sub: Option<ViewerSub>,
    #[arg(short = 'H', long, default_value = "127.0.0.1")]
    pub host: String,
    #[arg(short, long)]
    pub port: Option<u16>,
    #[command(flatten)]
    pub access: ServerAccessArgs,
    #[command(flatten)]
    pub boundary: HttpBoundaryArgs,
    /// RFB's legacy eight-byte password; policy mode also requires a scoped owner token.
    #[arg(long)]
    pub password: Option<String>,
    /// Private policy token for the VNC/clipboard owner (Debug and Connect scopes).
    #[arg(long)]
    pub vnc_token_file: Option<PathBuf>,
    /// Enable bounded bidirectional text clipboard sharing.
    #[arg(long)]
    pub share_clipboard: bool,
    /// Experimental Display/RTP HEVC via FFmpeg (kernel or userspace tunnel). Default: PNG screenshots.
    #[arg(long, global = true)]
    pub hevc: bool,
    /// Pin capture and touch binding to a specific CoreDevice displayId (defaults to the active panel).
    #[arg(long, global = true)]
    pub display_id: Option<u64>,
    /// Enable paired AAC-ELD audio decoding over /audio.bin (requires `viewer web --hevc` and ffmpeg).
    #[arg(long, global = true)]
    pub audio: bool,
    /// Recover this many disconnected media sessions after successful cleanup.
    #[arg(long, default_value_t = 3)]
    pub reconnect_attempts: u32,
    /// Initial reconnect delay; exponential backoff is capped at sixteen times this value.
    #[arg(long, default_value_t = 500)]
    pub reconnect_delay_ms: u64,
}
#[derive(Clone, Copy, Subcommand)]
pub enum ViewerSub {
    /// Serve PNG screenshots, flushed HID reports and text clipboard requests.
    Web,
    /// Serve the same decoded screenshots through RFB 3.8.
    Vnc,
    /// Synchronize local and device text clipboards until interrupted.
    Clipboard,
}
impl ViewerCmd {
    pub async fn run(self, udid: Option<String>) -> Result<()> {
        let udid = udid.ok_or_else(|| anyhow!("--udid required for viewer"))?;
        let (_, access) = self.access.load(&self.host).await?;
        match self.sub.unwrap_or(ViewerSub::Web) {
            ViewerSub::Web => {
                run_web_server(
                    udid,
                    &self.host,
                    self.port.unwrap_or(8080),
                    access,
                    self.boundary,
                    self.share_clipboard,
                    self.hevc,
                    self.display_id,
                    self.audio,
                    self.reconnect_attempts,
                    Duration::from_millis(self.reconnect_delay_ms),
                )
                .await
            }
            ViewerSub::Vnc => {
                if self.audio {
                    anyhow::bail!("--audio is only supported with `ios viewer web --hevc`");
                }
                run_vnc_server(
                    udid,
                    &self.host,
                    self.port.unwrap_or(5900),
                    access,
                    self.password,
                    self.vnc_token_file,
                    self.share_clipboard,
                    self.hevc,
                    self.display_id,
                    self.reconnect_attempts,
                    Duration::from_millis(self.reconnect_delay_ms),
                )
                .await
            }
            ViewerSub::Clipboard => {
                if self.audio {
                    anyhow::bail!("--audio is only supported with `ios viewer web --hevc`");
                }
                let principal = owner_principal(
                    &access,
                    self.vnc_token_file.as_deref(),
                    &udid,
                    self.port.unwrap_or(5900),
                )?;
                run_clipboard_sync(udid, principal).await
            }
        }
    }
}
fn owner_principal(
    access: &AccessControl,
    token: Option<&std::path::Path>,
    udid: &str,
    port: u16,
) -> Result<Principal> {
    let mut headers = axum::http::HeaderMap::new();
    if let Some(path) = token {
        let bytes = ios_core::secret_file::read_secret(path, 66)?;
        let token = std::str::from_utf8(&bytes)?.trim_end_matches(['\r', '\n']);
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {token}").parse()?,
        );
    }
    let principal = access
        .authenticate(&headers)
        .context("viewer credential rejected; policy-mode VNC requires --vnc-token-file")?;
    principal
        .require(Permission::Debug, Some(udid), None)
        .map_err(|_| anyhow!("viewer Debug device scope rejected"))?;
    principal
        .require(Permission::Connect, Some(udid), Some(port))
        .map_err(|_| anyhow!("viewer Connect device/port scope rejected"))?;
    Ok(principal)
}
#[derive(Clone, Copy)]
struct DeviceWorkerOptions {
    share_clipboard: bool,
    hevc: bool,
    tun_mode: Option<ios_core::TunMode>,
}

async fn spawn_device_worker(
    udid: String,
    options: DeviceWorkerOptions,
    requests: mpsc::Receiver<DeviceRequest>,
    frames: watch::Receiver<Option<media::DecodedFrame>>,
    display_target: watch::Receiver<media::DisplayTarget>,
    stop: watch::Receiver<bool>,
    native: crate::cmd::tunnel::NativeScope,
) -> Result<()> {
    let handle = tokio::runtime::Handle::current();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let (abort_tx, mut abort_rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("ios-viewer-device-worker".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let result = handle.block_on(async move {
                let worker = Box::pin(device_worker(
                    udid,
                    options,
                    requests,
                    frames,
                    display_target,
                    stop,
                    native,
                ));
                tokio::select! {
                    biased;
                    _ = &mut abort_rx => Ok(()),
                    res = worker => res,
                }
            });
            let _ = done_tx.send(result);
        })
        .context("failed to spawn viewer device worker thread")?;
    let _abort_guard = abort_tx;
    done_rx
        .await
        .map_err(|_| anyhow!("viewer device worker thread terminated unexpectedly"))?
}

async fn device_worker(
    udid: String,
    options: DeviceWorkerOptions,
    mut requests: mpsc::Receiver<DeviceRequest>,
    mut frames: watch::Receiver<Option<media::DecodedFrame>>,
    display_target: watch::Receiver<media::DisplayTarget>,
    mut stop: watch::Receiver<bool>,
    native: crate::cmd::tunnel::NativeScope,
) -> Result<()> {
    let mut device = DeviceInput::new(udid.clone(), options.share_clipboard, native)
        .with_display_target(display_target)
        .with_hevc_stream(options.hevc)
        .with_tun_mode(options.tun_mode);
    let operation = async {
        loop {
            let request = tokio::select! {
                biased;
                _ = stop.changed() => return Ok(()),
                request = requests.recv() => match request { Some(request) => request, None => return Ok(()) },
            };
            if request.reply.is_closed() { continue; }
            device.dimensions = frames.borrow_and_update().as_ref().map(|frame|(frame.width,frame.height)).unwrap_or((0,0));
            if !request.principal.allows(Permission::Debug, Some(&udid), None) {
                let _ = request.reply.send(Err(anyhow!("viewer request authorization revoked")));
                continue;
            }
            let work = async {
                match &request.command {
                    DeviceCommand::Input(action) => { Box::pin(device.apply(action)).await?; Ok(None) },
                    DeviceCommand::ReadClipboard => Box::pin(device.read_clipboard()).await,
                }
            };
            let result = tokio::select! {
                biased;
                _ = stop.changed() => return Ok(()),
                result = request.principal.run(tokio::time::timeout(OPERATION_TIMEOUT, Box::pin(work))) => {
                    result.map_err(|_| anyhow!("viewer request authorization revoked"))
                        .and_then(|value| value.context("viewer device operation deadline"))
                        .and_then(|value| value)
                }
            };
            let failed = result.is_err();
            let _ = request.reply.send(result);
            // A failed transition may have reached the device. Release before admitting another request.
            if failed { tokio::time::timeout(CLEANUP_TIMEOUT, Box::pin(device.close())).await.context("viewer failed transition cleanup deadline")??; }
        }
    }.await;
    let cleanup = tokio::time::timeout(CLEANUP_TIMEOUT, Box::pin(device.close()))
        .await
        .context("viewer device cleanup deadline")
        .and_then(|value| value);
    finish(operation, cleanup)
}
async fn join_owned(task: &mut JoinHandle<Result<()>>) -> Result<()> {
    match tokio::time::timeout(CLEANUP_TIMEOUT + OPERATION_TIMEOUT, &mut *task).await {
        Ok(joined) => joined.context("viewer child join failed")?,
        Err(error) => {
            task.abort();
            if let Err(join_error) = task.await {
                if !join_error.is_cancelled() {
                    return Err(join_error.into());
                }
            }
            Err(error.into())
        }
    }
}
pub(super) fn should_fallback_to_userspace(error: &anyhow::Error) -> bool {
    !matches!(
        crate::output::operation_error_class(error.as_ref()),
        ios_core::ErrorClass::DeviceNotFound
            | ios_core::ErrorClass::Cancelled
            | ios_core::ErrorClass::InvalidInput
            | ios_core::ErrorClass::ResourceLimit
    )
}

pub(super) async fn connect_display_tunnel(
    native: &crate::cmd::tunnel::NativeScope,
    udid: &str,
    preferred_mode: Option<ios_core::TunMode>,
    timeout: Duration,
) -> Result<(crate::cmd::tunnel::NativeConnection, ios_core::TunMode)> {
    let deadline = tokio::time::Instant::now() + timeout;
    if preferred_mode == Some(ios_core::TunMode::Userspace) {
        let device =
            tokio::time::timeout_at(deadline, native.connect(udid, ios_core::TunMode::Userspace))
                .await
                .context("Display userspace tunnel connection deadline")??;
        return Ok((device, ios_core::TunMode::Userspace));
    }
    match tokio::time::timeout_at(deadline, native.connect(udid, ios_core::TunMode::Kernel)).await {
        Ok(Ok(device)) => Ok((device, ios_core::TunMode::Kernel)),
        Ok(Err(kernel_err)) if should_fallback_to_userspace(&kernel_err) => {
            tracing::debug!(
                error_class = %crate::output::operation_error_class(kernel_err.as_ref()),
                "kernel tunnel unavailable for display stream; falling back to userspace tunnel"
            );
            if let Err(cleanup) = native.collect(CLEANUP_TIMEOUT).await {
                return finish(Err(kernel_err), Err(cleanup));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(kernel_err)
                    .context("Display tunnel connection deadline before userspace fallback");
            }
            let device = tokio::time::timeout(
                remaining,
                native.connect(udid, ios_core::TunMode::Userspace),
            )
            .await
            .context("Display userspace tunnel fallback deadline")?
            .with_context(|| {
                format!(
                    "failed to establish display tunnel over kernel ({}) or userspace",
                    crate::output::operation_error_class(kernel_err.as_ref())
                )
            })?;
            Ok((device, ios_core::TunMode::Userspace))
        }
        Ok(Err(kernel_err)) => Err(kernel_err),
        Err(elapsed) => {
            Err(anyhow::Error::new(elapsed).context("Display tunnel connection deadline"))
        }
    }
}

pub(super) async fn verify_display_service_available(
    device: &ios_core::ConnectedDevice,
) -> Result<()> {
    if let Some(rsd) = device.rsd() {
        if !rsd.services.contains_key(ios_core::display::SERVICE_NAME) {
            anyhow::bail!(
                "RSD service {} is unavailable on this device",
                ios_core::display::SERVICE_NAME
            );
        }
        return Ok(());
    }
    if let Some(catalogue) = device.current_rsd_catalogue() {
        if catalogue
            .service_port(ios_core::display::SERVICE_NAME)
            .is_none()
        {
            anyhow::bail!(
                "RSD service {} is unavailable on this device",
                ios_core::display::SERVICE_NAME
            );
        }
        return Ok(());
    }
    let (_xpc, metadata) = tokio::time::timeout(
        OPERATION_TIMEOUT,
        device.connect_xpc_service_with_metadata(ios_core::display::SERVICE_NAME),
    )
    .await
    .context("HEVC displayservice preflight deadline")?
    .with_context(|| {
        format!(
            "RSD service {} is unavailable on this device",
            ios_core::display::SERVICE_NAME
        )
    })?;
    if metadata.resolved_service_name.ends_with(".shim.remote") {
        anyhow::bail!(
            "RSD service {} resolved to shim {}; RemoteXPC display streaming is unsupported",
            ios_core::display::SERVICE_NAME,
            metadata.resolved_service_name
        );
    }
    Ok(())
}

async fn preflight_hevc_display(udid: &str) -> Result<ios_core::TunMode> {
    let version = crate::cmd::connect::probe_product_version(udid).await?;
    ios_core::display::ensure_display_stream_supported_version(&version.to_string())?;
    let native = crate::cmd::tunnel::NativeScope::new()?;
    let check = async {
        let (device, tun_mode) = connect_display_tunnel(&native, udid, None, OPERATION_TIMEOUT)
            .await
            .context("HEVC display preflight connection failed")?;
        verify_display_service_available(&device).await?;
        Ok(tun_mode)
    }
    .await;
    finish(
        check,
        native.close(OPERATION_TIMEOUT + CLEANUP_TIMEOUT).await,
    )
}
#[allow(clippy::too_many_arguments)]
async fn run_web_server(
    udid: String,
    host: &str,
    port: u16,
    access: AccessControl,
    boundary: HttpBoundaryArgs,
    share_clipboard: bool,
    hevc: bool,
    display_id: Option<u64>,
    audio: bool,
    reconnect_attempts: u32,
    reconnect_delay: Duration,
) -> Result<()> {
    let hevc_tun_mode = if hevc {
        Some(preflight_hevc_display(&udid).await?)
    } else {
        if audio {
            tracing::warn!("viewer --audio requires --hevc; continuing with screenshots only");
        }
        None
    };
    let listener = TcpListener::bind((loopback_address(host)?, port)).await?;
    let bound = listener.local_addr()?;
    let state = WebViewerState::new(access, udid.clone(), bound.port(), share_clipboard);
    let audio_tx = if hevc && audio {
        state.set_audio_enabled(true);
        Some(state.audio_tx.clone())
    } else {
        None
    };
    let router = boundary.validate()?.for_listener(bound).protect(
        create_viewer_router(state.clone()),
        crate::http_diagnostics::ErrorShape::Manager,
    );
    let (stop, stop_rx) = watch::channel(false);
    let native = crate::cmd::tunnel::NativeScope::new()?;
    let (frames, mut frame_rx) = watch::channel(None);
    let (display_target_tx, display_target_rx) = watch::channel(media::DisplayTarget {
        display_id: display_id.unwrap_or(1),
        ..Default::default()
    });
    let (requests, receiver) = mpsc::channel(8);
    *state.backend.write().await = Some(requests);
    let mut device = tokio::spawn(spawn_device_worker(
        udid.clone(),
        DeviceWorkerOptions {
            share_clipboard,
            hevc,
            tun_mode: hevc_tun_mode,
        },
        receiver,
        frame_rx.clone(),
        display_target_rx,
        stop_rx.clone(),
        native.clone(),
    ));
    let mut producer = tokio::spawn(media::produce_with_options(
        udid,
        frames,
        stop_rx.clone(),
        native.clone(),
        hevc,
        reconnect_attempts,
        reconnect_delay,
        media::ProduceOptions {
            display_id,
            display_target: Some(display_target_tx),
            audio_tx,
            tun_mode: hevc_tun_mode,
        },
    ));
    let state_frames = state.clone();
    let mut forward_stop = stop_rx.clone();
    let mut forward = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = forward_stop.changed() => return Ok(()),
                changed = frame_rx.changed() => {
                    if let Err(error) = changed {
                        state_frames.set_disconnected();
                        return Err(error).context("viewer frame producer ended");
                    }
                    let frame = frame_rx.borrow_and_update().clone();
                    match frame {
                        Some(frame) => {
                            state_frames
                                .push_timed_frame(
                                    "image/png",
                                    frame.png,
                                    frame.width as u32,
                                    frame.height as u32,
                                    frame.timestamp_ms,
                                    frame.timestamp_clock,
                                )
                                .await;
                        }
                        None => {
                            state_frames.set_online(false);
                        }
                    }
                }
            }
        }
    });
    crate::output::write_error_line(format_args!("Web viewer listening on http://{bound}/"))?;
    let mut shutdown = stop_rx;
    let mut server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                while !*shutdown.borrow() {
                    if shutdown.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
            .map_err(anyhow::Error::from)
    });
    let mut state_stop = state.stop_signal.subscribe();
    let mut server_finished = false;
    let mut producer_finished = false;
    let mut device_finished = false;
    let result = tokio::select! {
        signal = tokio::signal::ctrl_c() => signal.map_err(anyhow::Error::from),
        _ = async { if !*state_stop.borrow() { let _ = state_stop.changed().await; } } => Ok(()),
        result = &mut server => { server_finished = true; result.context("viewer HTTP task join failed").and_then(|value| value) },
        result = &mut producer => {
            producer_finished = true;
            state.set_disconnected();
            result.context("viewer capture task join failed").and_then(|value| value)
        },
        result = &mut device => { device_finished = true; result.context("viewer device task join failed").and_then(|value| value) },
    };
    stop.send_replace(true);
    state.trigger_stop();
    state.backend.write().await.take();
    let mut cleanup = join_owned(&mut forward).await;
    if !producer_finished {
        cleanup = finish(cleanup, join_owned(&mut producer).await);
    }
    if !device_finished {
        cleanup = finish(cleanup, join_owned(&mut device).await);
    }
    if !server_finished {
        cleanup = finish(cleanup, join_owned(&mut server).await);
    }
    cleanup = finish(
        cleanup,
        native.close(OPERATION_TIMEOUT + CLEANUP_TIMEOUT).await,
    );
    finish(result, cleanup)
}
pub(super) fn finish<T>(primary: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (primary, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error.context(ViewerCleanupOnlyFailure)),
        (Err(primary), Err(cleanup)) => Err(anyhow::Error::new(ViewerCleanupFailure {
            primary,
            cleanup,
        })),
    }
}
#[derive(Debug)]
struct ViewerCleanupOnlyFailure;
impl std::fmt::Display for ViewerCleanupOnlyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("viewer cleanup failed")
    }
}
impl std::error::Error for ViewerCleanupOnlyFailure {}
struct ViewerCleanupFailure {
    primary: anyhow::Error,
    cleanup: anyhow::Error,
}
impl std::fmt::Display for ViewerCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("viewer operation and cleanup failed")
    }
}
impl std::error::Error for ViewerCleanupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.primary.as_ref())
    }
}
impl std::fmt::Debug for ViewerCleanupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerCleanupFailure")
            .field(
                "primary_class",
                &ios_core::classify_error(self.primary.as_ref()),
            )
            .field(
                "cleanup_class",
                &ios_core::classify_error(self.cleanup.as_ref()),
            )
            .finish()
    }
}
#[allow(clippy::too_many_arguments)]
async fn run_vnc_server(
    udid: String,
    host: &str,
    port: u16,
    access: AccessControl,
    password: Option<String>,
    token: Option<PathBuf>,
    share_clipboard: bool,
    hevc: bool,
    display_id: Option<u64>,
    reconnect_attempts: u32,
    reconnect_delay: Duration,
) -> Result<()> {
    let policy_mode = access.authenticate(&axum::http::HeaderMap::new()).is_none();
    if policy_mode && password.is_none() {
        anyhow::bail!("policy-mode VNC requires --password and --vnc-token-file");
    }
    if let Some(password) = &password {
        anyhow::ensure!(
            !password.is_empty() && password.len() <= 8,
            "RFB password must contain 1..8 bytes; the protocol truncates longer passwords"
        );
    }
    let hevc_tun_mode = if hevc {
        Some(preflight_hevc_display(&udid).await?)
    } else {
        None
    };
    let listener = TcpListener::bind((loopback_address(host)?, port)).await?;
    let bound = listener.local_addr()?;
    let principal = owner_principal(&access, token.as_deref(), &udid, bound.port())?;
    let (stop, stop_rx) = watch::channel(false);
    let native = crate::cmd::tunnel::NativeScope::new()?;
    let (frames, mut frame_rx) = watch::channel(None);
    let (display_target_tx, display_target_rx) = watch::channel(media::DisplayTarget {
        display_id: display_id.unwrap_or(1),
        ..Default::default()
    });
    let (requests, receiver) = mpsc::channel(8);
    let state = VncServerState::new(0, 0, password, principal.clone(), share_clipboard, requests);
    let mut device = tokio::spawn(spawn_device_worker(
        udid.clone(),
        DeviceWorkerOptions {
            share_clipboard,
            hevc,
            tun_mode: hevc_tun_mode,
        },
        receiver,
        frame_rx.clone(),
        display_target_rx,
        stop_rx.clone(),
        native.clone(),
    ));
    let mut producer = tokio::spawn(media::produce_with_options(
        udid,
        frames,
        stop_rx,
        native.clone(),
        hevc,
        reconnect_attempts,
        reconnect_delay,
        media::ProduceOptions {
            display_id,
            display_target: Some(display_target_tx),
            audio_tx: None,
            tun_mode: hevc_tun_mode,
        },
    ));
    let mut sessions = JoinSet::new();
    crate::output::write_error_line(format_args!("VNC server listening on vnc://{bound}"))?;
    let mut producer_finished = false;
    let mut device_finished = false;
    let result = async {
        loop { tokio::select! {
            biased;
            _ = principal.clone().revoked() => return Err(anyhow!("viewer VNC authorization revoked")),
            signal = tokio::signal::ctrl_c() => return signal.map_err(anyhow::Error::from),
            result = &mut producer => { producer_finished = true; return result.context("viewer capture join failed").and_then(|value| value); },
            result = &mut device => { device_finished = true; return result.context("viewer device join failed").and_then(|value| value); },
            changed = frame_rx.changed() => {
                changed.context("viewer capture ended")?;
                let frame = frame_rx.borrow_and_update().clone();
                if let Some(frame) = frame { state.update_decoded_frame(frame).await; }
            }
            result = listener.accept() => {
                let (stream, peer) = result?;
                if !sessions.is_empty() { drop(stream); continue; }
                let state = state.clone();
                sessions.spawn(async move { VncSession::new(stream, peer, state).run().await });
            }
            joined = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(result) = joined { result.context("viewer VNC client join failed")??; }
            }
        } }
    }.await;
    state.stop();
    // Let a disconnected client's release commands run before stopping the device owner.
    let mut cleanup = Ok(());
    while let Some(result) = sessions.join_next().await {
        cleanup = finish(
            cleanup,
            result
                .context("viewer VNC client join failed")
                .and_then(|value| value),
        );
    }
    stop.send_replace(true);
    if !producer_finished {
        cleanup = finish(cleanup, join_owned(&mut producer).await);
    }
    if !device_finished {
        cleanup = finish(cleanup, join_owned(&mut device).await);
    }
    cleanup = finish(
        cleanup,
        native.close(OPERATION_TIMEOUT + CLEANUP_TIMEOUT).await,
    );
    finish(result, cleanup)
}
async fn run_clipboard_sync(udid: String, principal: Principal) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new().context("local clipboard unavailable")?;
    let native = crate::cmd::tunnel::NativeScope::new()?;
    let mut device = DeviceInput::new(udid, true, native.clone());
    let mut sync = clipboard::ClipboardSyncState::new();
    let mut interval = tokio::time::interval(Duration::from_millis(500));
    let mut baseline = true;
    let operation = async {
        loop {
            tokio::select! { biased;
                _ = principal.clone().revoked() => anyhow::bail!("clipboard owner authorization revoked"),
                signal = tokio::signal::ctrl_c() => return signal.map_err(anyhow::Error::from),
                _ = interval.tick() => {},
            }
            let work = async {
                if !baseline {
                    if let Ok(text) = clipboard.get_text() {
                        let payload = clipboard::ClipboardPayload::Text(text);
                        payload.validate_bounds()?;
                        if sync.should_sync(&payload, clipboard::ClipboardSource::Host) {
                            Box::pin(device.apply(&vnc::VncInputAction::ClipboardOut(payload))).await?;
                        }
                    }
                }
                if let Some(payload) = Box::pin(device.read_clipboard()).await? {
                    if sync.should_sync(&payload, clipboard::ClipboardSource::Device) {
                        if let clipboard::ClipboardPayload::Text(text) = payload { clipboard.set_text(text)?; }
                    }
                }
                baseline = false;
                Ok::<_, anyhow::Error>(())
            };
            principal.run(tokio::time::timeout(OPERATION_TIMEOUT, Box::pin(work))).await
                .map_err(|_| anyhow!("clipboard authorization revoked"))?.context("clipboard operation deadline")??;
        }
    }.await;
    let released = finish(
        operation,
        tokio::time::timeout(CLEANUP_TIMEOUT, Box::pin(device.close()))
            .await
            .context("clipboard cleanup deadline")
            .and_then(|value| value),
    );
    finish(
        released,
        native.close(OPERATION_TIMEOUT + CLEANUP_TIMEOUT).await,
    )
}
