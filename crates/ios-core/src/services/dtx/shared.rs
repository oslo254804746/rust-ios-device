//! Shared multiplexed DTX connection with per-channel message routing.
//!
//! [`SharedDtxConnection`] owns a single bidirectional DTX transport in background
//! reader and writer tasks, enabling multiple Instruments services (`sysmontap`,
//! `graphics.opengl`, `networking`, `deviceinfo`, `screenshot`,
//! `coreprofilesessiontap`, etc.) to open independent [`DtxChannelHandle`]s and
//! issue concurrent RPCs or stream incoming samples over one connection.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::AbortHandle;

use crate::proto::nskeyedarchiver_encode;

use super::codec::{
    checked_reply, encode_ack, encode_dtx, operation_with_timeout, read_reassembled_message,
    DtxError, DtxMemoryBudget, FragmentAccum, DEFAULT_DTX_MEMORY_BUDGET, MSG_METHOD_INVOCATION,
};
use super::primitive_enc::{encode_primitive_dict, PrimArg};
use super::types::{DtxMessage, DtxPayload, NSObject};

const DEFAULT_CHANNEL_QUEUE_CAPACITY: usize = 256;
const CHANNEL_ZERO_QUEUE_CAPACITY: usize = 256;
const WRITER_QUEUE_CAPACITY: usize = 256;
const MAX_SHARED_PENDING_REPLIES: usize = 1024;

#[derive(Clone)]
enum TerminalError {
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
    BadMagic(u32),
    Protocol(String),
}

impl TerminalError {
    fn from_dtx(err: &DtxError) -> Self {
        match err {
            DtxError::Io(io) => Self::Io {
                kind: io.kind(),
                message: io.to_string(),
            },
            DtxError::BadMagic(magic) => Self::BadMagic(*magic),
            DtxError::Protocol(msg) => Self::Protocol(msg.clone()),
        }
    }

    fn to_dtx(&self) -> DtxError {
        match self {
            Self::Io { kind, message } => DtxError::Io(std::io::Error::new(*kind, message.clone())),
            Self::BadMagic(magic) => DtxError::BadMagic(*magic),
            Self::Protocol(msg) => DtxError::Protocol(msg.clone()),
        }
    }
}

enum WriterCommand {
    Send {
        frame: Bytes,
        done: Option<oneshot::Sender<Result<(), DtxError>>>,
    },
    Shutdown {
        done: oneshot::Sender<Result<(), DtxError>>,
    },
}

struct ChannelQueueInner {
    messages: VecDeque<DtxMessage>,
    closed: bool,
}

struct ChannelQueue {
    inner: Mutex<ChannelQueueInner>,
    notify: Notify,
    capacity: usize,
}

impl ChannelQueue {
    fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(ChannelQueueInner {
                messages: VecDeque::new(),
                closed: false,
            }),
            notify: Notify::new(),
            capacity: capacity.max(1),
        }
    }

    fn push(&self, msg: DtxMessage) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return;
        }
        if guard.messages.len() >= self.capacity {
            if let Some(dropped) = guard.messages.pop_front() {
                tracing::warn!(
                    identifier = dropped.identifier,
                    channel_code = dropped.channel_code,
                    "DTX shared channel queue full; dropping oldest message"
                );
            }
        }
        guard.messages.push_back(msg);
        drop(guard);
        self.notify.notify_one();
    }

    fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        drop(guard);
        self.notify.notify_waiters();
    }

    fn close_and_clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.messages.clear();
        drop(guard);
        self.notify.notify_waiters();
    }
}

struct SharedState {
    closed: bool,
    terminal_error: Option<TerminalError>,
    pending_replies: HashMap<u32, oneshot::Sender<Result<DtxMessage, DtxError>>>,
    channels: HashMap<i32, Arc<ChannelQueue>>,
    channel_zero_subscribers: Vec<mpsc::Sender<DtxMessage>>,
}

struct SharedDtxCore {
    state: Mutex<SharedState>,
    next_id: AtomicU32,
    next_channel_code: AtomicI32,
    writer_tx: mpsc::Sender<WriterCommand>,
    reader_done: Notify,
    reader_finished: AtomicBool,
    channel_queue_capacity: usize,
}

impl SharedDtxCore {
    fn is_usable(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !state.closed && state.terminal_error.is_none()
    }

    fn closed_error(&self) -> DtxError {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = state.terminal_error {
            err.to_dtx()
        } else {
            DtxError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "DTX shared connection closed",
            ))
        }
    }

    fn fail_all(&self, err: DtxError) {
        let (pending, channels, terminal) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.terminal_error.is_none() {
                state.terminal_error = Some(TerminalError::from_dtx(&err));
            }
            state.closed = true;
            let terminal = state
                .terminal_error
                .clone()
                .unwrap_or_else(|| TerminalError::from_dtx(&err));
            let pending: Vec<_> = state.pending_replies.drain().collect();
            let channels: Vec<_> = state.channels.drain().map(|(_, q)| q).collect();
            state.channel_zero_subscribers.clear();
            (pending, channels, terminal)
        };

        for (_, waiter) in pending {
            let _ = waiter.send(Err(terminal.to_dtx()));
        }
        for queue in channels {
            queue.close();
        }
    }

    fn mark_closed_clean(&self) {
        let (pending, channels, terminal) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            let terminal = state.terminal_error.clone();
            let pending: Vec<_> = state.pending_replies.drain().collect();
            let channels: Vec<_> = state.channels.drain().map(|(_, q)| q).collect();
            state.channel_zero_subscribers.clear();
            (pending, channels, terminal)
        };

        for (_, waiter) in pending {
            let err = match &terminal {
                Some(t) => t.to_dtx(),
                None => DtxError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "DTX shared connection closed",
                )),
            };
            let _ = waiter.send(Err(err));
        }
        for queue in channels {
            queue.close();
        }
    }

    fn alloc_id(&self) -> Result<u32, DtxError> {
        let mut current = self.next_id.load(Ordering::Relaxed);
        loop {
            let next = current
                .checked_add(1)
                .ok_or_else(|| DtxError::Protocol("DTX message identifier exhausted".into()))?;
            match self.next_id.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(current),
                Err(actual) => current = actual,
            }
        }
    }

    fn alloc_channel_code(&self) -> Result<i32, DtxError> {
        let mut current = self.next_channel_code.load(Ordering::Relaxed);
        loop {
            let next = current
                .checked_add(1)
                .ok_or_else(|| DtxError::Protocol("DTX channel code exhausted".into()))?;
            match self.next_channel_code.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(current),
                Err(actual) => current = actual,
            }
        }
    }

    fn deregister_channel(&self, channel_code: i32) {
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.channels.remove(&channel_code)
        };
        if let Some(queue) = removed {
            queue.close_and_clear();
        }
    }

    fn broadcast_channel_zero(&self, msg: &DtxMessage) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .channel_zero_subscribers
            .retain(|tx| match tx.try_send(msg.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(
                        identifier = msg.identifier,
                        "DTX channel-0 subscriber queue full; dropping unsolicited message"
                    );
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
    }

    async fn send_frame(&self, frame: Bytes) -> Result<(), DtxError> {
        if !self.is_usable() {
            return Err(self.closed_error());
        }
        let (done_tx, done_rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCommand::Send {
                frame,
                done: Some(done_tx),
            })
            .await
            .map_err(|_| self.closed_error())?;
        done_rx.await.map_err(|_| self.closed_error())?
    }
}

struct SharedDtxInner {
    core: Arc<SharedDtxCore>,
    reader_abort: AbortHandle,
    writer_abort: AbortHandle,
}

impl Drop for SharedDtxInner {
    fn drop(&mut self) {
        self.core.mark_closed_clean();
        self.reader_abort.abort();
        self.writer_abort.abort();
    }
}

struct PendingReplyGuard<'a> {
    core: &'a SharedDtxCore,
    id: u32,
    active: bool,
}

impl<'a> PendingReplyGuard<'a> {
    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PendingReplyGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pending_replies.remove(&self.id);
        }
    }
}

struct ChannelRegistrationGuard<'a> {
    core: &'a SharedDtxCore,
    channel_code: i32,
    active: bool,
}

impl<'a> ChannelRegistrationGuard<'a> {
    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for ChannelRegistrationGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.core.deregister_channel(self.channel_code);
        }
    }
}

/// A cloneable, multiplexed DTX connection that supports concurrent Instruments
/// channels over a single underlying transport stream.
#[derive(Clone)]
pub struct SharedDtxConnection {
    inner: Arc<SharedDtxInner>,
}

impl std::fmt::Debug for SharedDtxConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedDtxConnection")
            .field("usable", &self.is_usable())
            .finish_non_exhaustive()
    }
}

impl SharedDtxConnection {
    /// Wrap a DTX transport stream in a multiplexed connection using the default
    /// 512 MiB receive-side memory budget.
    pub fn new<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::with_memory_limit(stream, DEFAULT_DTX_MEMORY_BUDGET)
    }

    /// Wrap a DTX transport stream with an explicit receive-side memory limit
    /// and default per-channel queue capacity.
    pub fn with_memory_limit<S>(stream: S, memory_limit: usize) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::with_limits(stream, memory_limit, DEFAULT_CHANNEL_QUEUE_CAPACITY)
    }

    /// Wrap a DTX transport stream with explicit receive-side memory limit and
    /// per-channel incoming queue capacity.
    pub fn with_limits<S>(stream: S, memory_limit: usize, channel_queue_capacity: usize) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (reader, writer) = tokio::io::split(stream);
        let (writer_tx, writer_rx) = mpsc::channel(WRITER_QUEUE_CAPACITY);

        let core = Arc::new(SharedDtxCore {
            state: Mutex::new(SharedState {
                closed: false,
                terminal_error: None,
                pending_replies: HashMap::new(),
                channels: HashMap::new(),
                channel_zero_subscribers: Vec::new(),
            }),
            // Start identifier at 5 and channel_code at 1 to match DtxConnection/go-ios.
            next_id: AtomicU32::new(5),
            next_channel_code: AtomicI32::new(1),
            writer_tx: writer_tx.clone(),
            reader_done: Notify::new(),
            reader_finished: AtomicBool::new(false),
            channel_queue_capacity: channel_queue_capacity.max(1),
        });

        let writer_core = Arc::clone(&core);
        let writer_handle = tokio::spawn(run_writer_task(writer, writer_rx, writer_core));

        let reader_core = Arc::clone(&core);
        let reader_handle = tokio::spawn(run_reader_task(
            reader,
            writer_tx,
            reader_core,
            memory_limit,
        ));

        Self {
            inner: Arc::new(SharedDtxInner {
                core,
                reader_abort: reader_handle.abort_handle(),
                writer_abort: writer_handle.abort_handle(),
            }),
        }
    }

    /// Whether the multiplexed connection is still open and free of terminal errors.
    pub fn is_usable(&self) -> bool {
        self.inner.core.is_usable()
    }

    /// Subscribe to unsolicited channel-0 `MethodInvocation` frames (such as
    /// `applicationStateNotification:` and `memoryLevelNotification:`).
    ///
    /// Subscribers receive a bounded queue; slow consumers drop newer frames
    /// instead of stalling the reader loop, and closed receivers are pruned
    /// automatically. Returns `None` from the receiver once the connection closes.
    pub fn subscribe_channel_zero(&self) -> mpsc::Receiver<DtxMessage> {
        let (tx, rx) = mpsc::channel(CHANNEL_ZERO_QUEUE_CAPACITY);
        let mut state = self
            .inner
            .core
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state
            .channel_zero_subscribers
            .retain(|sub| !sub.is_closed());
        if !state.closed && state.terminal_error.is_none() {
            state.channel_zero_subscribers.push(tx);
        }
        rx
    }

    /// Request a new DTX channel by service identifier on channel 0 and return an
    /// isolated [`DtxChannelHandle`] for concurrent RPCs and streaming reads.
    pub async fn request_channel(&self, service_name: &str) -> Result<DtxChannelHandle, DtxError> {
        let core = &self.inner.core;
        if !core.is_usable() {
            return Err(core.closed_error());
        }

        let channel_code = core.alloc_channel_code()?;
        let queue = Arc::new(ChannelQueue::new(core.channel_queue_capacity));

        // Register the channel queue BEFORE sending `_requestChannelWithCode:identifier:`
        // so unsolicited messages emitted immediately by the peer are never missed.
        {
            let mut state = core.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || state.terminal_error.is_some() {
                drop(state);
                return Err(core.closed_error());
            }
            state.channels.insert(channel_code, Arc::clone(&queue));
        }
        let reg_guard = ChannelRegistrationGuard {
            core,
            channel_code,
            active: true,
        };

        let arg_name = nskeyedarchiver_encode::archive_string(service_name);
        let response = self
            .method_call(
                0,
                "_requestChannelWithCode:identifier:",
                &[
                    PrimArg::Int32(channel_code),
                    PrimArg::Bytes(Bytes::from(arg_name)),
                ],
            )
            .await?;
        let msg = checked_reply(response)?;
        tracing::debug!(
            identifier = msg.identifier,
            conversation_idx = msg.conversation_idx,
            channel_code,
            "shared request_channel acknowledged"
        );

        reg_guard.disarm();
        Ok(DtxChannelHandle {
            shared: self.clone(),
            channel_code,
            service_name: service_name.to_string(),
            queue,
            deregistered: false,
        })
    }

    /// Request a new DTX channel within the given timeout budget.
    pub async fn request_channel_with_timeout(
        &self,
        service_name: &str,
        budget: Duration,
    ) -> Result<DtxChannelHandle, DtxError> {
        operation_with_timeout(budget, self.request_channel(service_name)).await
    }

    /// Invoke a method on `channel_code` (including channel `0` control calls)
    /// and await its correlated reply by message identifier.
    pub async fn method_call(
        &self,
        channel_code: i32,
        selector: &str,
        args: &[PrimArg],
    ) -> Result<DtxMessage, DtxError> {
        let core = &self.inner.core;
        if !core.is_usable() {
            return Err(core.closed_error());
        }

        let id = core.alloc_id()?;
        let sel_bytes = nskeyedarchiver_encode::archive_string(selector);
        let aux = if args.is_empty() {
            Bytes::new()
        } else {
            encode_primitive_dict(args)
        };
        let frame = encode_dtx(
            id,
            0,
            channel_code,
            true,
            MSG_METHOD_INVOCATION,
            &sel_bytes,
            &aux,
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut state = core.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed || state.terminal_error.is_some() {
                drop(state);
                return Err(core.closed_error());
            }
            if state.pending_replies.len() >= MAX_SHARED_PENDING_REPLIES {
                return Err(DtxError::Protocol(format!(
                    "DTX pending reply backlog full: {} entries exceeds {}",
                    state.pending_replies.len(),
                    MAX_SHARED_PENDING_REPLIES
                )));
            }
            state.pending_replies.insert(id, reply_tx);
        }
        let guard = PendingReplyGuard {
            core,
            id,
            active: true,
        };

        core.send_frame(frame).await?;
        tracing::debug!(
            selector = %crate::redaction::diagnostic_id(selector),
            id,
            channel = channel_code,
            "shared method_call sent"
        );

        let result = reply_rx.await.map_err(|_| core.closed_error())?;
        guard.disarm();
        result
    }

    /// Invoke a method on `channel_code` and await its reply within `budget`.
    pub async fn method_call_with_timeout(
        &self,
        channel_code: i32,
        selector: &str,
        args: &[PrimArg],
        budget: Duration,
    ) -> Result<DtxMessage, DtxError> {
        operation_with_timeout(budget, self.method_call(channel_code, selector, args)).await
    }

    /// Fire-and-forget method invocation on `channel_code`.
    pub async fn method_call_async(
        &self,
        channel_code: i32,
        selector: &str,
        args: &[PrimArg],
    ) -> Result<(), DtxError> {
        let core = &self.inner.core;
        if !core.is_usable() {
            return Err(core.closed_error());
        }
        let id = core.alloc_id()?;
        let sel_bytes = nskeyedarchiver_encode::archive_string(selector);
        let aux = if args.is_empty() {
            Bytes::new()
        } else {
            encode_primitive_dict(args)
        };
        let frame = encode_dtx(
            id,
            0,
            channel_code,
            false,
            MSG_METHOD_INVOCATION,
            &sel_bytes,
            &aux,
        );
        core.send_frame(frame).await
    }

    /// Send a DTX ACK frame for an incoming message that requested a reply.
    pub async fn send_ack(&self, msg: &DtxMessage) -> Result<(), DtxError> {
        self.inner.core.send_frame(encode_ack(msg)).await
    }

    /// Close the multiplexed connection, shutting down the underlying write half
    /// and waiting up to `budget` for the reader loop to observe peer EOF.
    pub async fn close(&self, budget: Duration) -> Result<(), DtxError> {
        let core = &self.inner.core;
        core.mark_closed_clean();
        if budget.is_zero() {
            self.inner.reader_abort.abort();
            self.inner.writer_abort.abort();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "DTX close has zero remaining budget",
            )
            .into());
        }

        let shutdown_op = async {
            let (done_tx, done_rx) = oneshot::channel();
            if core
                .writer_tx
                .send(WriterCommand::Shutdown { done: done_tx })
                .await
                .is_ok()
            {
                if let Ok(res) = done_rx.await {
                    res?;
                }
            }

            loop {
                let notified = core.reader_done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if core.reader_finished.load(Ordering::Acquire) {
                    return Ok(());
                }
                notified.await;
            }
        };

        let result = tokio::time::timeout(budget, shutdown_op).await;
        self.inner.reader_abort.abort();
        self.inner.writer_abort.abort();
        match result {
            Ok(inner) => inner,
            Err(source) => Err(DtxError::Io(crate::error::context::retained_io(
                std::io::ErrorKind::TimedOut,
                "DTX shared transport close deadline",
                source,
            ))),
        }
    }
}

/// Per-channel handle attached to a [`SharedDtxConnection`].
///
/// Each handle owns an isolated bounded queue for incoming messages routed to its
/// `channel_code` and automatically deregisters itself from the connection on [`Drop`].
pub struct DtxChannelHandle {
    shared: SharedDtxConnection,
    channel_code: i32,
    service_name: String,
    queue: Arc<ChannelQueue>,
    deregistered: bool,
}

impl std::fmt::Debug for DtxChannelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DtxChannelHandle")
            .field("channel_code", &self.channel_code)
            .field(
                "service",
                &crate::redaction::diagnostic_id(&self.service_name),
            )
            .field("usable", &self.is_usable())
            .finish_non_exhaustive()
    }
}

impl DtxChannelHandle {
    /// The channel code assigned to this channel.
    pub fn channel_code(&self) -> i32 {
        self.channel_code
    }

    /// The Instruments service identifier requested for this channel.
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// Borrow the underlying [`SharedDtxConnection`].
    pub fn connection(&self) -> &SharedDtxConnection {
        &self.shared
    }

    /// Whether the underlying shared connection is still usable and this channel is open.
    pub fn is_usable(&self) -> bool {
        if self.deregistered || !self.shared.is_usable() {
            return false;
        }
        let guard = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
        !guard.closed
    }

    /// Invoke a method on this channel and await the correlated reply.
    pub async fn method_call(
        &self,
        selector: &str,
        args: &[PrimArg],
    ) -> Result<DtxMessage, DtxError> {
        self.shared
            .method_call(self.channel_code, selector, args)
            .await
    }

    /// Invoke a method on this channel and await the reply within `budget`.
    pub async fn method_call_with_timeout(
        &self,
        selector: &str,
        args: &[PrimArg],
        budget: Duration,
    ) -> Result<DtxMessage, DtxError> {
        self.shared
            .method_call_with_timeout(self.channel_code, selector, args, budget)
            .await
    }

    /// Fire-and-forget method invocation on this channel.
    pub async fn method_call_async(
        &self,
        selector: &str,
        args: &[PrimArg],
    ) -> Result<(), DtxError> {
        self.shared
            .method_call_async(self.channel_code, selector, args)
            .await
    }

    /// Send an ACK frame for a received message on this channel.
    pub async fn send_ack(&self, msg: &DtxMessage) -> Result<(), DtxError> {
        self.shared.send_ack(msg).await
    }

    /// Receive the next incoming message routed to this channel.
    ///
    /// This method is cancel-safe: dropping the future before completion leaves
    /// all queued messages intact.
    pub async fn recv(&mut self) -> Result<DtxMessage, DtxError> {
        loop {
            let notified = self.queue.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut guard = self.queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(msg) = guard.messages.pop_front() {
                    return Ok(msg);
                }
                if guard.closed {
                    drop(guard);
                    let core = &self.shared.inner.core;
                    if core.is_usable() {
                        return Err(DtxError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!("DTX channel {} closed", self.channel_code),
                        )));
                    }
                    return Err(core.closed_error());
                }
            }
            notified.await;
        }
    }

    /// Receive the next incoming message routed to this channel within `budget`.
    pub async fn recv_with_timeout(&mut self, budget: Duration) -> Result<DtxMessage, DtxError> {
        operation_with_timeout(budget, self.recv()).await
    }

    /// Notify the peer via channel 0 `_channelCanceled:` and deregister this channel.
    pub async fn cancel(mut self) -> Result<(), DtxError> {
        self.deregister_now();
        self.shared
            .method_call_async(0, "_channelCanceled:", &[PrimArg::Int32(self.channel_code)])
            .await
    }

    fn deregister_now(&mut self) {
        if !self.deregistered {
            self.deregistered = true;
            self.shared.inner.core.deregister_channel(self.channel_code);
            self.queue.close_and_clear();
        }
    }
}

impl Drop for DtxChannelHandle {
    fn drop(&mut self) {
        self.deregister_now();
    }
}

async fn run_writer_task<W>(
    mut writer: W,
    mut rx: mpsc::Receiver<WriterCommand>,
    core: Arc<SharedDtxCore>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    while let Some(cmd) = rx.recv().await {
        match cmd {
            WriterCommand::Send { frame, done } => {
                let result = async {
                    writer.write_all(&frame).await?;
                    writer.flush().await?;
                    Ok::<(), DtxError>(())
                }
                .await;
                match result {
                    Ok(()) => {
                        if let Some(tx) = done {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    Err(err) => {
                        let clone = TerminalError::from_dtx(&err).to_dtx();
                        core.fail_all(clone);
                        if let Some(tx) = done {
                            let _ = tx.send(Err(err));
                        }
                        break;
                    }
                }
            }
            WriterCommand::Shutdown { done } => {
                let result = writer.shutdown().await.map_err(DtxError::from);
                let _ = done.send(result);
                break;
            }
        }
    }
}

async fn run_reader_task<R>(
    mut reader: R,
    writer_tx: mpsc::Sender<WriterCommand>,
    core: Arc<SharedDtxCore>,
    memory_limit: usize,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut fragments: HashMap<u32, FragmentAccum> = HashMap::new();
    let mut memory_budget = DtxMemoryBudget::new(memory_limit);

    loop {
        let msg =
            match read_reassembled_message(&mut reader, &mut fragments, &mut memory_budget).await {
                Ok(msg) => msg,
                Err(err) => {
                    core.fail_all(err);
                    break;
                }
            };

        // 1. Reply to an outstanding host RPC, matched by identifier.
        if msg.conversation_idx > 0 {
            let waiter = {
                let mut state = core.state.lock().unwrap_or_else(|e| e.into_inner());
                state.pending_replies.remove(&msg.identifier)
            };
            if let Some(tx) = waiter {
                let _ = tx.send(Ok(msg));
            }
            continue;
        }

        // 2. Peer-initiated channel 0 control traffic (e.g. capability announcements,
        //    `_channelCanceled:`, or unsolicited notifications such as
        //    `applicationStateNotification:` and `memoryLevelNotification:`).
        if msg.channel_code == 0 {
            if msg.expects_reply {
                let _ = writer_tx.try_send(WriterCommand::Send {
                    frame: encode_ack(&msg),
                    done: None,
                });
            }
            let mut is_channel_canceled = false;
            if let DtxPayload::MethodInvocation {
                ref selector,
                ref args,
            } = msg.payload
            {
                if selector == "_channelCanceled:" {
                    is_channel_canceled = true;
                    if let Some(canceled) = args.first().and_then(|v| match v {
                        NSObject::Int(n) => i32::try_from(*n).ok(),
                        NSObject::Uint(n) => i32::try_from(*n).ok(),
                        _ => None,
                    }) {
                        let removed = {
                            let mut state = core.state.lock().unwrap_or_else(|e| e.into_inner());
                            state.channels.remove(&canceled)
                        };
                        if let Some(queue) = removed {
                            queue.close();
                        }
                    }
                }
            }
            if !is_channel_canceled && matches!(msg.payload, DtxPayload::MethodInvocation { .. }) {
                core.broadcast_channel_zero(&msg);
            }
            continue;
        }

        // 3. Route channel-scoped messages to the owning `DtxChannelHandle`.
        let target_queue = {
            let state = core.state.lock().unwrap_or_else(|e| e.into_inner());
            state.channels.get(&msg.channel_code).cloned().or_else(|| {
                if msg.channel_code < 0 {
                    msg.channel_code
                        .checked_neg()
                        .and_then(|pos| state.channels.get(&pos).cloned())
                } else {
                    None
                }
            })
        };

        if let Some(queue) = target_queue {
            queue.push(msg);
        } else if msg.expects_reply {
            let _ = writer_tx.try_send(WriterCommand::Send {
                frame: encode_ack(&msg),
                done: None,
            });
        }
    }

    core.reader_finished.store(true, Ordering::Release);
    core.reader_done.notify_waiters();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::{BufMut, Bytes, BytesMut};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::proto::dtx::DTX_MAGIC;
    use crate::services::dtx::codec::read_dtx_frame;

    const MSG_RESPONSE: u32 = 3;

    fn encode_reply_fragment(
        identifier: u32,
        frag_idx: u16,
        frag_cnt: u16,
        channel_code: i32,
        msg_len: usize,
        body: &[u8],
    ) -> Bytes {
        let mut out = BytesMut::with_capacity(32 + body.len());
        out.put_u32(DTX_MAGIC);
        out.put_u32_le(32);
        out.put_u16_le(frag_idx);
        out.put_u16_le(frag_cnt);
        out.put_u32_le(msg_len as u32);
        out.put_u32_le(identifier);
        out.put_u32_le(1); // conv_idx = 1 (reply)
        out.put_u32_le(channel_code as u32);
        out.put_u32_le(0); // expects_reply = false
        out.put_slice(body);
        out.freeze()
    }

    #[tokio::test]
    async fn shared_dtx_concurrent_rpcs_out_of_order_and_channel0_auto_ack() {
        let (client, mut peer) = tokio::io::duplex(16384);
        let shared = SharedDtxConnection::new(client);

        let server = tokio::spawn(async move {
            // Peer proactively announces capabilities on channel 0 expecting an ACK
            let cap_sel = nskeyedarchiver_encode::archive_string("_notifyOfPublishedCapabilities:");
            peer.write_all(&encode_dtx(
                1,
                0,
                0,
                true,
                MSG_METHOD_INVOCATION,
                &cap_sel,
                &[],
            ))
            .await
            .unwrap();

            // Read 3 frames: 2 channel requests + 1 ACK for capability announcement (any order)
            let mut saw_ack = false;
            let mut ch_reqs = Vec::new();
            while !saw_ack || ch_reqs.len() < 2 {
                let frame = read_dtx_frame(&mut peer).await.unwrap();
                if frame.identifier == 1 && frame.conversation_idx == 1 {
                    saw_ack = true;
                } else {
                    ch_reqs.push(frame);
                }
            }
            // Reply to the 2 channel requests in reverse order
            for req in ch_reqs.into_iter().rev() {
                peer.write_all(&encode_dtx(
                    req.identifier,
                    1,
                    0,
                    false,
                    MSG_RESPONSE,
                    &[],
                    &[],
                ))
                .await
                .unwrap();
            }

            // Read two concurrent RPCs from the two channels
            let rpc_a = read_dtx_frame(&mut peer).await.unwrap();
            let rpc_b = read_dtx_frame(&mut peer).await.unwrap();

            // Reply to rpc_b BEFORE rpc_a, and split rpc_a's reply into 2 fragments
            let payload_b = nskeyedarchiver_encode::archive_string("reply-b");
            peer.write_all(&encode_dtx(
                rpc_b.identifier,
                1,
                rpc_b.channel_code,
                false,
                MSG_RESPONSE,
                &payload_b,
                &[],
            ))
            .await
            .unwrap();

            let full_a = encode_dtx(
                rpc_a.identifier,
                1,
                rpc_a.channel_code,
                false,
                MSG_RESPONSE,
                &nskeyedarchiver_encode::archive_string("reply-a"),
                &[],
            );
            let body_a = &full_a[32..];
            let mid = body_a.len() / 2;
            peer.write_all(&encode_reply_fragment(
                rpc_a.identifier,
                0,
                3,
                rpc_a.channel_code,
                body_a.len(),
                &[],
            ))
            .await
            .unwrap();
            peer.write_all(&encode_reply_fragment(
                rpc_a.identifier,
                1,
                3,
                rpc_a.channel_code,
                mid,
                &body_a[..mid],
            ))
            .await
            .unwrap();
            peer.write_all(&encode_reply_fragment(
                rpc_a.identifier,
                2,
                3,
                rpc_a.channel_code,
                body_a.len() - mid,
                &body_a[mid..],
            ))
            .await
            .unwrap();

            // Keep peer alive until client closes
            let mut sink = Vec::new();
            let _ = peer.read_to_end(&mut sink).await;
        });

        let (ch1_res, ch2_res) = tokio::join!(
            shared.request_channel("com.example.svc.one"),
            shared.request_channel("com.example.svc.two"),
        );
        let ch1 = ch1_res.unwrap();
        let ch2 = ch2_res.unwrap();
        assert_ne!(ch1.channel_code(), ch2.channel_code());

        let (r1, r2) = tokio::join!(ch1.method_call("opOne", &[]), ch2.method_call("opTwo", &[]),);
        let s1 = match r1.unwrap().payload {
            DtxPayload::Response(NSObject::String(s)) => s,
            other => panic!("unexpected payload: {other:?}"),
        };
        let s2 = match r2.unwrap().payload {
            DtxPayload::Response(NSObject::String(s)) => s,
            other => panic!("unexpected payload: {other:?}"),
        };
        let mut replies = vec![s1, s2];
        replies.sort();
        assert_eq!(replies, vec!["reply-a", "reply-b"]);

        drop(ch1);
        drop(ch2);
        shared.close(Duration::from_secs(1)).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn shared_dtx_propagates_eof_and_protocol_errors_to_all_waiters_and_channels() {
        for send_bad_magic in [false, true] {
            let (client, mut peer) = tokio::io::duplex(8192);
            let shared = SharedDtxConnection::new(client);

            let server = tokio::spawn(async move {
                for _ in 0..2 {
                    let req = read_dtx_frame(&mut peer).await.unwrap();
                    peer.write_all(&encode_dtx(
                        req.identifier,
                        1,
                        0,
                        false,
                        MSG_RESPONSE,
                        &[],
                        &[],
                    ))
                    .await
                    .unwrap();
                }
                // Consume the two pending RPCs, then fail transport
                let _ = read_dtx_frame(&mut peer).await.unwrap();
                let _ = read_dtx_frame(&mut peer).await.unwrap();
                if send_bad_magic {
                    let mut bad = [0u8; 32];
                    bad[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_be_bytes());
                    peer.write_all(&bad).await.unwrap();
                }
                drop(peer);
            });

            let mut ch1 = shared.request_channel("svc.one").await.unwrap();
            let mut ch2 = shared.request_channel("svc.two").await.unwrap();

            let shared_a = shared.clone();
            let shared_b = shared.clone();
            let ch1_code = ch1.channel_code();
            let ch2_code = ch2.channel_code();

            let (rpc1, rpc2, recv1, recv2) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(
                    shared_a.method_call(ch1_code, "hangA", &[]),
                    shared_b.method_call(ch2_code, "hangB", &[]),
                    ch1.recv(),
                    ch2.recv(),
                )
            })
            .await
            .expect("all concurrent callers must wake immediately on transport failure");

            server.await.unwrap();
            assert!(!shared.is_usable());

            for err in [
                rpc1.unwrap_err(),
                rpc2.unwrap_err(),
                recv1.unwrap_err(),
                recv2.unwrap_err(),
                shared.request_channel("svc.after").await.unwrap_err(),
            ] {
                if send_bad_magic {
                    assert!(matches!(err, DtxError::BadMagic(0xDEAD_BEEF)));
                } else {
                    assert!(
                        matches!(err, DtxError::Io(ref io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
                        "expected UnexpectedEof, got {err:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn shared_dtx_drop_cancel_slow_consumer_isolation_and_late_reply_discard() {
        let (client, mut peer) = tokio::io::duplex(16384);
        let shared = SharedDtxConnection::with_limits(client, DEFAULT_DTX_MEMORY_BUDGET, 4);

        let server = tokio::spawn(async move {
            // Open 3 channels
            let mut codes = Vec::new();
            for _ in 0..3 {
                let req = read_dtx_frame(&mut peer).await.unwrap();
                let code = match req.payload {
                    DtxPayload::MethodInvocation { ref args, .. } => match args.first() {
                        Some(NSObject::Int(c)) => *c as i32,
                        Some(NSObject::Uint(c)) => *c as i32,
                        other => panic!("unexpected channel code arg: {other:?}"),
                    },
                    other => panic!("unexpected req: {other:?}"),
                };
                codes.push(code);
                peer.write_all(&encode_dtx(
                    req.identifier,
                    1,
                    0,
                    false,
                    MSG_RESPONSE,
                    &[],
                    &[],
                ))
                .await
                .unwrap();
            }

            // Flood slow channel 1 with 12 messages (queue capacity is 4)
            for i in 0..12i64 {
                let body = nskeyedarchiver_encode::archive_int(i);
                peer.write_all(&encode_dtx(
                    100 + i as u32,
                    0,
                    -codes[0],
                    false,
                    MSG_RESPONSE,
                    &body,
                    &[],
                ))
                .await
                .unwrap();
            }
            // Send message on channel 2 right after; must NOT be blocked by channel 1!
            let body2 = nskeyedarchiver_encode::archive_string("fast-ch2");
            peer.write_all(&encode_dtx(
                200,
                0,
                -codes[1],
                false,
                MSG_RESPONSE,
                &body2,
                &[],
            ))
            .await
            .unwrap();

            // Read cancelled RPC on channel 3, wait until client drops channel 2,
            // send late reply + fresh RPC reply + peer _channelCanceled: for channel 1.
            let cancelled_rpc = read_dtx_frame(&mut peer).await.unwrap();
            let fresh_rpc = read_dtx_frame(&mut peer).await.unwrap();
            // Send late reply for cancelled_rpc first — must be discarded cleanly!
            let late = nskeyedarchiver_encode::archive_string("stale-reply");
            peer.write_all(&encode_dtx(
                cancelled_rpc.identifier,
                1,
                cancelled_rpc.channel_code,
                false,
                MSG_RESPONSE,
                &late,
                &[],
            ))
            .await
            .unwrap();
            let fresh = nskeyedarchiver_encode::archive_string("fresh-reply");
            peer.write_all(&encode_dtx(
                fresh_rpc.identifier,
                1,
                fresh_rpc.channel_code,
                false,
                MSG_RESPONSE,
                &fresh,
                &[],
            ))
            .await
            .unwrap();

            // Send unsolicited expects_reply message to dropped channel 2 -> must be auto-ACKed
            let orphan = nskeyedarchiver_encode::archive_string("orphan");
            peer.write_all(&encode_dtx(
                301,
                0,
                -codes[1],
                true,
                MSG_RESPONSE,
                &orphan,
                &[],
            ))
            .await
            .unwrap();
            let ack = read_dtx_frame(&mut peer).await.unwrap();
            assert_eq!(ack.identifier, 301);
            assert_eq!(ack.conversation_idx, 1);

            // Server cancels channel 1 via channel 0 `_channelCanceled:`
            let sel = nskeyedarchiver_encode::archive_string("_channelCanceled:");
            let aux = encode_primitive_dict(&[PrimArg::Int32(codes[0])]);
            peer.write_all(&encode_dtx(
                302,
                0,
                0,
                false,
                MSG_METHOD_INVOCATION,
                &sel,
                &aux,
            ))
            .await
            .unwrap();

            // Keep channel 3 alive for one more message
            let alive = nskeyedarchiver_encode::archive_string("ch3-still-alive");
            peer.write_all(&encode_dtx(
                303,
                0,
                -codes[2],
                false,
                MSG_RESPONSE,
                &alive,
                &[],
            ))
            .await
            .unwrap();

            let mut sink = Vec::new();
            let _ = peer.read_to_end(&mut sink).await;
        });

        let mut ch1 = shared.request_channel("svc.slow").await.unwrap();
        let mut ch2 = shared.request_channel("svc.fast").await.unwrap();
        let mut ch3 = shared.request_channel("svc.ctrl").await.unwrap();

        // Fast channel 2 receives immediately without reading slow channel 1
        let msg2 = tokio::time::timeout(Duration::from_secs(1), ch2.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            msg2.payload,
            DtxPayload::Response(NSObject::String(ref s)) if s == "fast-ch2"
        ));

        // Drop channel 2 early
        drop(ch2);

        // Cancelled/timed-out RPC must NOT poison the connection or leak its late reply
        let err = ch3
            .method_call_with_timeout("willTimeout", &[], Duration::from_millis(25))
            .await
            .unwrap_err();
        assert_eq!(crate::classify_error(&err), crate::ErrorClass::Timeout);
        assert!(shared.is_usable());

        let fresh_reply = ch3.method_call("freshOp", &[]).await.unwrap();
        assert!(matches!(
            fresh_reply.payload,
            DtxPayload::Response(NSObject::String(ref s)) if s == "fresh-reply"
        ));

        // Channel 3 continues receiving even after channel 1 is canceled by peer
        let msg3 = tokio::time::timeout(Duration::from_secs(1), ch3.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            msg3.payload,
            DtxPayload::Response(NSObject::String(ref s)) if s == "ch3-still-alive"
        ));

        // Drain channel 1's 4 retained newest messages (8..12), then observe channel-closed EOF
        let mut got = Vec::new();
        for _ in 0..4 {
            let msg = ch1.recv().await.unwrap();
            if let DtxPayload::Response(NSObject::Int(v)) = msg.payload {
                got.push(v);
            }
        }
        assert_eq!(got, vec![8, 9, 10, 11]);
        let ch1_err = ch1.recv().await.unwrap_err();
        assert!(matches!(
            ch1_err,
            DtxError::Io(ref io) if io.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        assert!(shared.is_usable());

        drop(ch1);
        drop(ch3);
        drop(shared);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("dropping all handles must close transport so peer observes EOF")
            .unwrap();
    }

    #[tokio::test]
    async fn shared_dtx_channel_zero_fans_out_and_prunes_closed_subscribers() {
        let (client, mut peer) = tokio::io::duplex(8192);
        let shared = SharedDtxConnection::new(client);

        let mut rx_keep = shared.subscribe_channel_zero();
        let rx_drop = shared.subscribe_channel_zero();
        let mut rx_also = shared.subscribe_channel_zero();
        drop(rx_drop);

        let (release_eof_tx, release_eof_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            // Unsolicited channel-0 push expecting ACK (should auto-ACK and fan out).
            let sel = nskeyedarchiver_encode::archive_string("applicationStateNotification:");
            let aux = encode_primitive_dict(&[PrimArg::Bytes(Bytes::from(
                nskeyedarchiver_encode::archive_dict(vec![(
                    "appName".to_string(),
                    plist::Value::String("Demo".to_string()),
                )]),
            ))]);
            peer.write_all(&encode_dtx(
                42,
                0,
                0,
                true,
                MSG_METHOD_INVOCATION,
                &sel,
                &aux,
            ))
            .await
            .unwrap();

            let ack = read_dtx_frame(&mut peer).await.unwrap();
            assert_eq!(ack.identifier, 42);
            assert_eq!(ack.conversation_idx, 1);

            // Second unsolicited notification (memoryLevelNotification:).
            let mem_sel = nskeyedarchiver_encode::archive_string("memoryLevelNotification:");
            peer.write_all(&encode_dtx(
                43,
                0,
                0,
                false,
                MSG_METHOD_INVOCATION,
                &mem_sel,
                &[],
            ))
            .await
            .unwrap();

            // `_channelCanceled:` must be handled internally without forwarding.
            let cancel_sel = nskeyedarchiver_encode::archive_string("_channelCanceled:");
            let cancel_aux = encode_primitive_dict(&[PrimArg::Int32(99)]);
            peer.write_all(&encode_dtx(
                44,
                0,
                0,
                false,
                MSG_METHOD_INVOCATION,
                &cancel_sel,
                &cancel_aux,
            ))
            .await
            .unwrap();

            let _ = release_eof_rx.await;
            drop(peer);
        });

        for rx in [&mut rx_keep, &mut rx_also] {
            let first = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .expect("first notification");
            assert_eq!(first.identifier, 42);
            assert!(matches!(
                first.payload,
                DtxPayload::MethodInvocation { ref selector, .. }
                if selector == "applicationStateNotification:"
            ));

            let second = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .expect("second notification");
            assert_eq!(second.identifier, 43);
            assert!(matches!(
                second.payload,
                DtxPayload::MethodInvocation { ref selector, .. }
                if selector == "memoryLevelNotification:"
            ));
        }

        // Closed receiver must have been pruned while the connection is still live.
        {
            let state = shared
                .inner
                .core
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert_eq!(state.channel_zero_subscribers.len(), 2);
        }

        let _ = release_eof_tx.send(());
        for rx in [&mut rx_keep, &mut rx_also] {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .unwrap()
                    .is_none(),
                "channel-0 subscribers must close cleanly on EOF and skip _channelCanceled:"
            );
        }

        // Closed receiver must have been pruned from the subscriber list.
        {
            let state = shared
                .inner
                .core
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(state.channel_zero_subscribers.is_empty());
        }

        // Subscribing after EOF returns an immediately closed receiver.
        let mut rx_after = shared.subscribe_channel_zero();
        assert!(rx_after.recv().await.is_none());

        server.await.unwrap();
    }
}
