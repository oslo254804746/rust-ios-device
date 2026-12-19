//! kcdata initial stackshot and raw kdebug (`RAW_VERSION2` / `RAW_VERSION3`) callstack parser.
//!
//! Reference: pymobiledevice3 `core_profile_session_tap.py`, `stackshot.py`,
//! and `pykdebugparser` (`kd_buf_parser.py`, `trace_handlers/perf.py`).

use std::collections::{BTreeMap, HashMap};

use uuid::Uuid;

crate::redaction::error_debug!(StackshotError);

/// kcdata magic starting an initial stackshot buffer.
pub const KCDATA_BUFFER_BEGIN_STACKSHOT: u32 = 0x59A2_5807;
/// Raw kdebug trace version 2 magic (`RAW_VERSION2`).
pub const KDEBUG_RAW_VERSION2: u32 = 0x55AA_0200;
/// Raw kdebug trace version 3 magic (`RAW_VERSION3`).
pub const KDEBUG_RAW_VERSION3: u32 = 0x55AA_0300;
/// Length of the 4-byte raw version prefix.
pub const KDEBUG_RAW_VERSION_SIZE: usize = 4;
/// Size of `KdHeaderV2` (`<I8x4xIQ256x`, 284 bytes).
pub const KDEBUG_HEADER_V2_SIZE: usize = 284;
/// Size of a 64-bit `kd_threadmap` entry (`tid: u64, pid: u32, process: [u8; 20]`).
pub const KDEBUG_THREADMAP_ENTRY_SIZE: usize = 32;
/// Alignment of event records following a `RAW_VERSION2` header and threadmap.
pub const KDEBUG_V2_EVENTS_ALIGNMENT: usize = 4096;
/// Size of a single 64-bit `kd_buf` event record.
pub const KDEBUG_RECORD_SIZE: usize = 64;

const KCDATA_TYPE_ARRAY_PAD0: u32 = 0x20;
const KCDATA_TYPE_ARRAY_PADF: u32 = 0x2F;
const KCDATA_TYPE_CONTAINER_BEGIN: u32 = 0x13;
const KCDATA_TYPE_CONTAINER_END: u32 = 0x14;
const KCDATA_TYPE_LIBRARY_LOADINFO64: u32 = 0x31;
const KCDATA_TYPE_BUFFER_END: u32 = 0xF191_58ED;

const STACKSHOT_KCCONTAINER_TASK: u32 = 0x903;
const STACKSHOT_KCCONTAINER_THREAD: u32 = 0x904;
const STACKSHOT_KCTYPE_TASK_SNAPSHOT: u32 = 0x905;
const STACKSHOT_KCTYPE_THREAD_SNAPSHOT: u32 = 0x906;
const STACKSHOT_KCTYPE_SHAREDCACHE_LOADINFO: u32 = 0x908;
const STACKSHOT_KCTYPE_THREAD_NAME: u32 = 0x909;
const STACKSHOT_KCTYPE_KERN_STACKLR64: u32 = 0x914;
const STACKSHOT_KCTYPE_USER_STACKLR64: u32 = 0x916;
const STACKSHOT_KCTYPE_KERNELCACHE_LOADINFO: u32 = 0x91C;
const STACKSHOT_KCTYPE_THREAD_DISPATCH_QUEUE_LABEL: u32 = 0x928;
const STACKSHOT_KCTYPE_LOADINFO64_TEXT_EXEC: u32 = 0x92E;

const EVENT_DYLD_UUID_MAP_A: u32 = 0x1F05_0000;
const EVENT_DYLD_UUID_SHARED_CACHE_A: u32 = 0x1F05_0028;
const EVENT_PERF_EVENT: u32 = 0x2500_0000;
const EVENT_PERF_THD_DATA: u32 = 0x2501_0004;
const EVENT_PERF_THD_CSWITCH: u32 = 0x2501_0014;
const EVENT_PERF_STK_KDATA: u32 = 0x2502_000C;
const EVENT_PERF_STK_UDATA: u32 = 0x2502_0010;
const EVENT_PERF_STK_KHDR: u32 = 0x2502_0014;
const EVENT_PERF_STK_UHDR: u32 = 0x2502_0018;

const SAMPLER_KSTACK: u64 = 0x04;
const SAMPLER_USTACK: u64 = 0x08;
const CALLSTACK_TRUNCATED: u64 = 0x10;

const TRACEV3_STACKSHOT_END: &[u8] = b"stackshot_out_fl";
const TRACEV3_THREADMAP_TAG: [u8; 8] = [0x00, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
const TRACEV3_EVENTS_TAG: [u8; 8] = [0x00, 0x1E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
const TRACEV3_MORE_EVENTS: [u8; 8] = [0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];

const MAX_CONTAINER_DEPTH: usize = 16;
const MAX_CALLSTACK_FRAMES: usize = 512;
const MAX_THREADMAP_ENTRIES: usize = 65_536;
const KCDATA_ITEM_HEADER_SIZE: usize = 16;
const TASK_SNAPSHOT_MIN_SIZE: usize = 120;
const THREAD_SNAPSHOT_MIN_SIZE: usize = 104;
const LOADINFO64_SIZE: usize = 24;
const SHAREDCACHE_LOADINFO_V2_SIZE: usize = 32;

/// Error returned when parsing a kcdata stackshot buffer.
#[derive(thiserror::Error)]
pub enum StackshotError {
    #[error("stackshot protocol error: {0}")]
    Protocol(String),
}

/// Shared cache load info extracted from a kcdata stackshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SharedCacheLoadInfo {
    /// Shared cache slide (`imageLoadAddress` in kcdata).
    pub load_address: u64,
    /// Slid base address (`imageSlidBaseAddress` in kcdata v2).
    pub slid_base_address: Option<u64>,
    /// Uppercase hyphenated UUID string.
    pub uuid: String,
}

/// Loaded Mach-O binary or kernel image metadata extracted from a stackshot or dyld trace event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LoadedImage {
    pub load_address: u64,
    pub uuid: String,
    pub path: Option<String>,
    pub is_kernel: bool,
}

/// Thread snapshot extracted from a kcdata stackshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StackshotThread {
    pub thread_id: u64,
    pub name: Option<String>,
    pub dispatch_queue: Option<String>,
    pub state: u32,
    pub user_frames: Vec<u64>,
    pub kernel_frames: Vec<u64>,
}

/// Process snapshot extracted from a kcdata stackshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StackshotProcess {
    pub pid: i32,
    pub name: String,
    pub shared_cache: Option<SharedCacheLoadInfo>,
    pub images: Vec<LoadedImage>,
    pub kernel_images: Vec<LoadedImage>,
    pub threads: Vec<StackshotThread>,
}

/// Parsed initial kcdata stackshot containing process, thread, and image load tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Stackshot {
    pub shared_cache: Option<SharedCacheLoadInfo>,
    pub processes: BTreeMap<i32, StackshotProcess>,
    pub threads_to_pids: HashMap<u64, i32>,
    pub kernel_images: Vec<LoadedImage>,
}

impl Stackshot {
    /// Resolve the shared cache entry for `pid`, preferring task-level info (iOS 17.1+ / 27)
    /// and falling back to the top-level stackshot shared cache entry.
    pub fn shared_cache_for_pid(&self, pid: Option<i32>) -> Option<&SharedCacheLoadInfo> {
        if let Some(pid) = pid {
            if let Some(proc_info) = self.processes.get(&pid) {
                if let Some(cache) = proc_info.shared_cache.as_ref() {
                    return Some(cache);
                }
            }
        }
        self.shared_cache.as_ref()
    }

    /// Find the loaded user image containing `address` for `pid`, returning `(image, offset)`.
    pub fn find_image(&self, pid: Option<i32>, address: u64) -> Option<(&LoadedImage, u64)> {
        let pid = pid?;
        let proc_info = self.processes.get(&pid)?;
        find_closest_image(&proc_info.images, address)
    }

    /// Find the loaded kernel image containing `address`, returning `(image, offset)`.
    pub fn find_kernel_image(&self, address: u64) -> Option<(&LoadedImage, u64)> {
        find_closest_image(&self.kernel_images, address)
    }
}

/// Returns `true` if `data` begins with the kcdata stackshot magic.
pub fn is_stackshot_chunk(data: &[u8]) -> bool {
    read_u32_le(data, 0) == Some(KCDATA_BUFFER_BEGIN_STACKSHOT)
}

/// Parse a raw kcdata initial stackshot buffer with strict bounds checking.
pub fn parse_kcdata_stackshot(data: &[u8]) -> Result<Stackshot, StackshotError> {
    if !is_stackshot_chunk(data) {
        return Err(StackshotError::Protocol(
            "buffer does not start with KCDATA_BUFFER_BEGIN_STACKSHOT".into(),
        ));
    }

    let mut stackshot = Stackshot::default();
    let mut containers: Vec<ContainerFrame> = Vec::new();
    let mut offset = 0usize;
    let mut saw_end = false;

    while offset < data.len() {
        let item_type = read_u32_le(data, offset)
            .ok_or_else(|| StackshotError::Protocol("truncated kcdata item type".into()))?;
        let size = read_u32_le(data, offset + 4)
            .ok_or_else(|| StackshotError::Protocol("truncated kcdata item size".into()))?
            as usize;
        let flags = read_u64_le(data, offset + 8)
            .ok_or_else(|| StackshotError::Protocol("truncated kcdata item flags".into()))?;

        let payload_start = offset
            .checked_add(KCDATA_ITEM_HEADER_SIZE)
            .ok_or_else(|| StackshotError::Protocol("kcdata item offset overflow".into()))?;
        let payload_end = payload_start
            .checked_add(size)
            .ok_or_else(|| StackshotError::Protocol("kcdata item size overflow".into()))?;
        let payload = data
            .get(payload_start..payload_end)
            .ok_or_else(|| StackshotError::Protocol("truncated kcdata item payload".into()))?;

        offset = payload_end;

        if item_type == KCDATA_BUFFER_BEGIN_STACKSHOT {
            continue;
        }
        if item_type == KCDATA_TYPE_BUFFER_END {
            saw_end = true;
            break;
        }
        if item_type == KCDATA_TYPE_CONTAINER_BEGIN {
            if containers.len() >= MAX_CONTAINER_DEPTH {
                return Err(StackshotError::Protocol(
                    "kcdata container nesting exceeds limit".into(),
                ));
            }
            let kind = read_u32_le(payload, 0).ok_or_else(|| {
                StackshotError::Protocol("truncated kcdata container header".into())
            })?;
            containers.push(match kind {
                STACKSHOT_KCCONTAINER_TASK => ContainerFrame::Task(TaskBuilder::default()),
                STACKSHOT_KCCONTAINER_THREAD => ContainerFrame::Thread(ThreadBuilder {
                    thread_id: flags,
                    ..ThreadBuilder::default()
                }),
                _other => ContainerFrame::Other,
            });
            continue;
        }
        if item_type == KCDATA_TYPE_CONTAINER_END {
            if let Some(frame) = containers.pop() {
                finish_container(frame, &mut containers, &mut stackshot);
            }
            continue;
        }

        if (KCDATA_TYPE_ARRAY_PAD0..=KCDATA_TYPE_ARRAY_PADF).contains(&item_type) {
            let padding = (item_type & 0x0F) as usize;
            let elem_type = (flags >> 32) as u32;
            let elem_count = (flags & 0xFFFF_FFFF) as usize;
            if let Some(content_len) = payload.len().checked_sub(padding) {
                let content = &payload[..content_len];
                parse_kcdata_array(
                    elem_type,
                    elem_count,
                    content,
                    &mut containers,
                    &mut stackshot,
                );
            }
            continue;
        }

        apply_kcdata_item(item_type, payload, &mut containers, &mut stackshot);
    }

    // Flush any unclosed containers cleanly in case a capture ended right before END markers.
    while let Some(frame) = containers.pop() {
        finish_container(frame, &mut containers, &mut stackshot);
    }

    if !saw_end && stackshot.processes.is_empty() && stackshot.shared_cache.is_none() {
        return Err(StackshotError::Protocol(
            "kcdata stackshot ended before buffer end marker".into(),
        ));
    }

    finalize_stackshot(&mut stackshot);
    Ok(stackshot)
}

#[derive(Default)]
struct TaskBuilder {
    pid: Option<i32>,
    name: String,
    shared_cache: Option<SharedCacheLoadInfo>,
    images: Vec<LoadedImage>,
    kernel_images: Vec<LoadedImage>,
    threads: Vec<StackshotThread>,
}

#[derive(Default)]
struct ThreadBuilder {
    thread_id: u64,
    name: Option<String>,
    dispatch_queue: Option<String>,
    state: u32,
    user_frames: Vec<u64>,
    kernel_frames: Vec<u64>,
}

enum ContainerFrame {
    Task(TaskBuilder),
    Thread(ThreadBuilder),
    Other,
}

fn finish_container(
    frame: ContainerFrame,
    containers: &mut [ContainerFrame],
    stackshot: &mut Stackshot,
) {
    match frame {
        ContainerFrame::Thread(thread) => {
            let built = StackshotThread {
                thread_id: thread.thread_id,
                name: thread.name,
                dispatch_queue: thread.dispatch_queue,
                state: thread.state,
                user_frames: thread.user_frames,
                kernel_frames: thread.kernel_frames,
            };
            for parent in containers.iter_mut().rev() {
                if let ContainerFrame::Task(task) = parent {
                    task.threads.push(built);
                    break;
                }
            }
        }
        ContainerFrame::Task(task) => {
            if let Some(pid) = task.pid {
                for thread in &task.threads {
                    stackshot.threads_to_pids.insert(thread.thread_id, pid);
                }
                if pid == 0 {
                    stackshot
                        .kernel_images
                        .extend(task.kernel_images.iter().cloned());
                }
                stackshot.processes.insert(
                    pid,
                    StackshotProcess {
                        pid,
                        name: task.name,
                        shared_cache: task.shared_cache,
                        images: task.images,
                        kernel_images: task.kernel_images,
                        threads: task.threads,
                    },
                );
            }
        }
        ContainerFrame::Other => {}
    }
}

fn finalize_stackshot(stackshot: &mut Stackshot) {
    for proc_info in stackshot.processes.values_mut() {
        proc_info.images.sort_by_key(|img| img.load_address);
        proc_info.kernel_images.sort_by_key(|img| img.load_address);
    }
    stackshot.kernel_images.sort_by_key(|img| img.load_address);
}

fn apply_kcdata_item(
    item_type: u32,
    payload: &[u8],
    containers: &mut [ContainerFrame],
    stackshot: &mut Stackshot,
) {
    match item_type {
        STACKSHOT_KCTYPE_TASK_SNAPSHOT => {
            if payload.len() < TASK_SNAPSHOT_MIN_SIZE {
                return;
            }
            let Some(pid) = read_i32_le(payload, 84) else {
                return;
            };
            let name = read_cstr_lossy(&payload[88..120]);
            if let Some(task) = current_task_mut(containers) {
                task.pid = Some(pid);
                task.name = name;
            }
        }
        STACKSHOT_KCTYPE_SHAREDCACHE_LOADINFO => {
            if let Some(info) = parse_shared_cache_info(payload) {
                if let Some(task) = current_task_mut(containers) {
                    task.shared_cache = Some(info);
                } else {
                    stackshot.shared_cache = Some(info);
                }
            }
        }
        KCDATA_TYPE_LIBRARY_LOADINFO64 => {
            if let Some(img) = parse_load_info64(payload, false) {
                if let Some(task) = current_task_mut(containers) {
                    task.images.push(img);
                }
            }
        }
        STACKSHOT_KCTYPE_LOADINFO64_TEXT_EXEC | STACKSHOT_KCTYPE_KERNELCACHE_LOADINFO => {
            if let Some(img) = parse_load_info64(payload, true) {
                if let Some(task) = current_task_mut(containers) {
                    task.kernel_images.push(img);
                } else {
                    stackshot.kernel_images.push(img);
                }
            }
        }
        STACKSHOT_KCTYPE_THREAD_SNAPSHOT => {
            if payload.len() < THREAD_SNAPSHOT_MIN_SIZE {
                return;
            }
            let Some(tid) = read_u64_le(payload, 0) else {
                return;
            };
            let Some(state) = read_u32_le(payload, 88) else {
                return;
            };
            if let Some(thread) = current_thread_mut(containers) {
                thread.thread_id = tid;
                thread.state = state;
            }
        }
        STACKSHOT_KCTYPE_THREAD_NAME => {
            let name = read_cstr_lossy(payload.get(..64).unwrap_or(payload));
            if !name.is_empty() {
                if let Some(thread) = current_thread_mut(containers) {
                    thread.name = Some(name);
                }
            }
        }
        STACKSHOT_KCTYPE_THREAD_DISPATCH_QUEUE_LABEL => {
            let label = read_cstr_lossy(payload);
            if !label.is_empty() {
                if let Some(thread) = current_thread_mut(containers) {
                    thread.dispatch_queue = Some(label);
                }
            }
        }
        STACKSHOT_KCTYPE_USER_STACKLR64 => {
            if let Some(lr) = read_u64_le(payload, 0) {
                if lr != 0 {
                    if let Some(thread) = current_thread_mut(containers) {
                        thread.user_frames.push(lr);
                    }
                }
            }
        }
        STACKSHOT_KCTYPE_KERN_STACKLR64 => {
            if let Some(lr) = read_u64_le(payload, 0) {
                if lr != 0 {
                    if let Some(thread) = current_thread_mut(containers) {
                        thread.kernel_frames.push(lr);
                    }
                }
            }
        }
        _ => {}
    }
}

fn parse_kcdata_array(
    elem_type: u32,
    elem_count: usize,
    content: &[u8],
    containers: &mut [ContainerFrame],
    stackshot: &mut Stackshot,
) {
    let elem_size = match elem_type {
        KCDATA_TYPE_LIBRARY_LOADINFO64
        | STACKSHOT_KCTYPE_LOADINFO64_TEXT_EXEC
        | STACKSHOT_KCTYPE_KERNELCACHE_LOADINFO => LOADINFO64_SIZE,
        STACKSHOT_KCTYPE_USER_STACKLR64 | STACKSHOT_KCTYPE_KERN_STACKLR64 => 8,
        _ => return,
    };

    let count = elem_count.min(content.len() / elem_size);

    for idx in 0..count {
        let start = idx * elem_size;
        let end = start + elem_size;
        if let Some(elem) = content.get(start..end) {
            apply_kcdata_item(elem_type, elem, containers, stackshot);
        }
    }
}

fn current_task_mut(containers: &mut [ContainerFrame]) -> Option<&mut TaskBuilder> {
    containers.iter_mut().rev().find_map(|frame| match frame {
        ContainerFrame::Task(task) => Some(task),
        _ => None,
    })
}

fn current_thread_mut(containers: &mut [ContainerFrame]) -> Option<&mut ThreadBuilder> {
    containers.iter_mut().rev().find_map(|frame| match frame {
        ContainerFrame::Thread(thread) => Some(thread),
        _ => None,
    })
}

fn parse_shared_cache_info(payload: &[u8]) -> Option<SharedCacheLoadInfo> {
    let load_address = read_u64_le(payload, 0)?;
    let uuid = read_uuid_upper(payload, 8)?;
    let slid_base_address = if payload.len() >= SHAREDCACHE_LOADINFO_V2_SIZE {
        read_u64_le(payload, 24)
    } else {
        None
    };
    Some(SharedCacheLoadInfo {
        load_address,
        slid_base_address,
        uuid,
    })
}

fn parse_load_info64(payload: &[u8], is_kernel: bool) -> Option<LoadedImage> {
    let load_address = read_u64_le(payload, 0)?;
    let uuid = read_uuid_upper(payload, 8)?;
    Some(LoadedImage {
        load_address,
        uuid,
        path: None,
        is_kernel,
    })
}

fn find_closest_image(images: &[LoadedImage], address: u64) -> Option<(&LoadedImage, u64)> {
    let idx = images.partition_point(|img| img.load_address <= address);
    if idx == 0 {
        return None;
    }
    let image = &images[idx - 1];
    let offset = address.checked_sub(image.load_address)?;
    Some((image, offset))
}

/// Decoded 64-byte `kd_buf` event record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdebugRecord {
    pub timestamp: u64,
    pub args: [u64; 4],
    pub tid: u64,
    pub debug_id: u32,
    pub cpu_id: u32,
}

impl KdebugRecord {
    /// Return `debug_id` masked to remove the 2-bit function qualifier.
    pub fn event_id(&self) -> u32 {
        self.debug_id & 0xFFFF_FFFC
    }

    /// Decode a single 64-byte little-endian `kd_buf` slice.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < KDEBUG_RECORD_SIZE {
            return None;
        }
        Some(Self {
            timestamp: read_u64_le(bytes, 0)?,
            args: [
                read_u64_le(bytes, 8)?,
                read_u64_le(bytes, 16)?,
                read_u64_le(bytes, 24)?,
                read_u64_le(bytes, 32)?,
            ],
            tid: read_u64_le(bytes, 40)?,
            debug_id: read_u32_le(bytes, 48)?,
            cpu_id: read_u32_le(bytes, 52)?,
        })
    }
}

/// Thread-to-process mapping entry from a `RAW_VERSION2` / `RAW_VERSION3` header threadmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMapEntry {
    pub tid: u64,
    pub pid: i32,
    pub process: String,
}

/// A sampled kernel or user callstack reconstructed from kperf kdebug events.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CallstackSample {
    pub timestamp: u64,
    pub tid: u64,
    pub pid: Option<i32>,
    pub process: Option<String>,
    pub is_kernel: bool,
    pub truncated: bool,
    pub frames: Vec<u64>,
}

/// A callstack frame mapped to its loaded binary image and optional symbol name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedCallstackFrame {
    pub address: u64,
    pub image_uuid: Option<String>,
    pub image_name: Option<String>,
    pub image_offset: Option<u64>,
    pub symbol: Option<String>,
    pub symbol_offset: Option<u64>,
    pub is_kernel: bool,
}

#[derive(Debug, Default)]
struct PendingPerfSample {
    timestamp: u64,
    tid: u64,
    pid: Option<i32>,
    sample_what: u64,
    has_perf_event: bool,
    kstack_expected: Option<usize>,
    kstack_truncated: bool,
    kstack_frames: Vec<u64>,
    ustack_expected: Option<usize>,
    ustack_truncated: bool,
    ustack_frames: Vec<u64>,
}

impl PendingPerfSample {
    fn is_complete(&self) -> bool {
        if !self.has_perf_event {
            let k_done = self
                .kstack_expected
                .is_some_and(|expected| self.kstack_frames.len() >= expected);
            let u_done = self
                .ustack_expected
                .is_some_and(|expected| self.ustack_frames.len() >= expected);
            return k_done || u_done;
        }
        let want_k = (self.sample_what & SAMPLER_KSTACK) != 0;
        let want_u = (self.sample_what & SAMPLER_USTACK) != 0;
        if !want_k && !want_u {
            return false;
        }
        let k_ready = !want_k
            || self
                .kstack_expected
                .is_some_and(|expected| self.kstack_frames.len() >= expected);
        let u_ready = !want_u
            || self
                .ustack_expected
                .is_some_and(|expected| self.ustack_frames.len() >= expected);
        k_ready && u_ready
    }
}

/// Stateful stream parser turning coreprofilesessiontap chunks into callstack samples.
#[derive(Debug, Default)]
pub struct CallstackStreamParser {
    started: bool,
    stackshot: Option<Stackshot>,
    threads_to_pids: HashMap<u64, i32>,
    pids_to_names: HashMap<i32, String>,
    dynamic_images: HashMap<i32, Vec<LoadedImage>>,
    global_dynamic_images: Vec<LoadedImage>,
    pending: HashMap<u64, PendingPerfSample>,
}

impl CallstackStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow the parsed initial kcdata stackshot, if received.
    pub fn stackshot(&self) -> Option<&Stackshot> {
        self.stackshot.as_ref()
    }

    /// Look up the process name recorded for `pid`.
    pub fn process_name(&self, pid: i32) -> Option<&str> {
        self.pids_to_names.get(&pid).map(String::as_str)
    }

    /// Look up the PID associated with `tid`.
    pub fn pid_for_tid(&self, tid: u64) -> Option<i32> {
        self.threads_to_pids.get(&tid).copied()
    }

    /// Feed a raw chunk from `coreprofilesessiontap` and return any completed callstack samples.
    pub fn feed_chunk(&mut self, chunk: &[u8]) -> Vec<CallstackSample> {
        if chunk.is_empty() || chunk.starts_with(b"bplist") {
            return Vec::new();
        }
        if is_stackshot_chunk(chunk) {
            if let Ok(stackshot) = parse_kcdata_stackshot(chunk) {
                self.install_stackshot(stackshot);
            }
            return Vec::new();
        }

        let mut samples = Vec::new();
        if !self.started {
            if let Some(version) = read_u32_le(chunk, 0) {
                if version == KDEBUG_RAW_VERSION2 {
                    self.started = true;
                    let (threadmap, events) = split_raw_v2_chunk(chunk);
                    self.apply_threadmap(&threadmap);
                    self.feed_event_bytes(events, &mut samples);
                    return samples;
                }
                if version == KDEBUG_RAW_VERSION3 {
                    self.started = true;
                    let (threadmap, blocks) = split_raw_v3_chunk(chunk);
                    self.apply_threadmap(&threadmap);
                    for block in blocks {
                        self.feed_event_bytes(block, &mut samples);
                    }
                    return samples;
                }
            }
            self.started = true;
        }

        self.feed_event_bytes(chunk, &mut samples);
        samples
    }

    /// Flush any pending callstack samples buffered at stream shutdown.
    pub fn flush(&mut self) -> Vec<CallstackSample> {
        let mut keys: Vec<u64> = self.pending.keys().copied().collect();
        keys.sort_unstable();
        let mut samples = Vec::new();
        for tid in keys {
            if let Some(pending) = self.pending.remove(&tid) {
                self.emit_pending(pending, &mut samples);
            }
        }
        samples
    }

    /// Map each raw return address in `sample` to its loaded image metadata.
    pub fn resolve_sample(&self, sample: &CallstackSample) -> Vec<ResolvedCallstackFrame> {
        sample
            .frames
            .iter()
            .copied()
            .filter(|&addr| addr != 0)
            .map(|address| self.resolve_frame(sample.pid, address, sample.is_kernel))
            .collect()
    }

    fn resolve_frame(
        &self,
        pid: Option<i32>,
        address: u64,
        is_kernel: bool,
    ) -> ResolvedCallstackFrame {
        if is_kernel {
            if let Some(stackshot) = self.stackshot.as_ref() {
                if let Some((image, offset)) = stackshot.find_kernel_image(address) {
                    return ResolvedCallstackFrame {
                        address,
                        image_uuid: Some(image.uuid.clone()),
                        image_name: Some(image_display_name(image)),
                        image_offset: Some(offset),
                        symbol: None,
                        symbol_offset: None,
                        is_kernel: true,
                    };
                }
            }
            return ResolvedCallstackFrame {
                address,
                image_uuid: None,
                image_name: None,
                image_offset: None,
                symbol: None,
                symbol_offset: None,
                is_kernel: true,
            };
        }

        if let Some(stackshot) = self.stackshot.as_ref() {
            if let Some((image, offset)) = stackshot.find_image(pid, address) {
                return ResolvedCallstackFrame {
                    address,
                    image_uuid: Some(image.uuid.clone()),
                    image_name: Some(image_display_name(image)),
                    image_offset: Some(offset),
                    symbol: None,
                    symbol_offset: None,
                    is_kernel: false,
                };
            }
        }

        if let Some(pid) = pid {
            if let Some(images) = self.dynamic_images.get(&pid) {
                if let Some((image, offset)) = find_closest_image(images, address) {
                    return ResolvedCallstackFrame {
                        address,
                        image_uuid: Some(image.uuid.clone()),
                        image_name: Some(image_display_name(image)),
                        image_offset: Some(offset),
                        symbol: None,
                        symbol_offset: None,
                        is_kernel: false,
                    };
                }
            }
        }

        if let Some((image, offset)) = find_closest_image(&self.global_dynamic_images, address) {
            return ResolvedCallstackFrame {
                address,
                image_uuid: Some(image.uuid.clone()),
                image_name: Some(image_display_name(image)),
                image_offset: Some(offset),
                symbol: None,
                symbol_offset: None,
                is_kernel: false,
            };
        }

        if let Some(stackshot) = self.stackshot.as_ref() {
            if let Some(shared_cache) = stackshot.shared_cache_for_pid(pid) {
                let slid_base = shared_cache.slid_base_address.unwrap_or(0);
                if slid_base != 0 && address >= slid_base {
                    return ResolvedCallstackFrame {
                        address,
                        image_uuid: Some(shared_cache.uuid.clone()),
                        image_name: Some("dyld_shared_cache".to_string()),
                        image_offset: Some(address - slid_base),
                        symbol: None,
                        symbol_offset: None,
                        is_kernel: false,
                    };
                }
            }
        }

        ResolvedCallstackFrame {
            address,
            image_uuid: None,
            image_name: None,
            image_offset: None,
            symbol: None,
            symbol_offset: None,
            is_kernel: false,
        }
    }

    fn install_stackshot(&mut self, stackshot: Stackshot) {
        for (&tid, &pid) in &stackshot.threads_to_pids {
            self.threads_to_pids.insert(tid, pid);
        }
        for (&pid, proc_info) in &stackshot.processes {
            if !proc_info.name.is_empty() {
                self.pids_to_names.insert(pid, proc_info.name.clone());
            }
        }
        self.stackshot = Some(stackshot);
    }

    fn apply_threadmap(&mut self, entries: &[ThreadMapEntry]) {
        for entry in entries {
            // XNU encodes kernel_task (pid 0) as pid 1 in kd_threadmap.
            let pid = if entry.pid == 1 && entry.process == "kernel_task" {
                0
            } else {
                entry.pid
            };
            self.threads_to_pids.insert(entry.tid, pid);
            if !entry.process.is_empty() {
                self.pids_to_names.insert(pid, entry.process.clone());
            }
        }
    }

    fn feed_event_bytes(&mut self, bytes: &[u8], out: &mut Vec<CallstackSample>) {
        for record_bytes in bytes.chunks_exact(KDEBUG_RECORD_SIZE) {
            if let Some(record) = KdebugRecord::parse(record_bytes) {
                self.process_record(record, out);
            }
        }
    }

    fn process_record(&mut self, record: KdebugRecord, out: &mut Vec<CallstackSample>) {
        match record.event_id() {
            EVENT_DYLD_UUID_MAP_A | EVENT_DYLD_UUID_SHARED_CACHE_A => {
                let mut uuid_bytes = [0u8; 16];
                uuid_bytes[..8].copy_from_slice(&record.args[0].to_le_bytes());
                uuid_bytes[8..].copy_from_slice(&record.args[1].to_le_bytes());
                let image = LoadedImage {
                    load_address: record.args[2],
                    uuid: Uuid::from_bytes(uuid_bytes)
                        .hyphenated()
                        .to_string()
                        .to_ascii_uppercase(),
                    path: None,
                    is_kernel: false,
                };
                if let Some(pid) = self.threads_to_pids.get(&record.tid).copied() {
                    insert_sorted_image(self.dynamic_images.entry(pid).or_default(), image);
                } else {
                    insert_sorted_image(&mut self.global_dynamic_images, image);
                }
            }
            EVENT_PERF_EVENT => {
                if let Some(prev) = self.pending.remove(&record.tid) {
                    self.emit_pending(prev, out);
                }
                let pid = self.threads_to_pids.get(&record.tid).copied();
                self.pending.insert(
                    record.tid,
                    PendingPerfSample {
                        timestamp: record.timestamp,
                        tid: record.tid,
                        pid,
                        sample_what: record.args[0],
                        has_perf_event: true,
                        ..PendingPerfSample::default()
                    },
                );
            }
            EVENT_PERF_THD_DATA => {
                let pid = record.args[0] as i32;
                let tid = record.args[1];
                self.threads_to_pids.insert(tid, pid);
                if let Some(pending) = self.pending.get_mut(&record.tid) {
                    pending.pid = Some(pid);
                }
            }
            EVENT_PERF_THD_CSWITCH => {
                let tid = record.args[0];
                let pid = record.args[1] as i32;
                self.threads_to_pids.entry(tid).or_insert(pid);
            }
            EVENT_PERF_STK_UHDR => {
                let flags = record.args[0];
                let nframes = (record.args[1] as usize).min(MAX_CALLSTACK_FRAMES);
                let pid = self.threads_to_pids.get(&record.tid).copied();
                let pending = self
                    .pending
                    .entry(record.tid)
                    .or_insert_with(|| PendingPerfSample {
                        timestamp: record.timestamp,
                        tid: record.tid,
                        pid,
                        ..PendingPerfSample::default()
                    });
                pending.ustack_expected = Some(nframes);
                pending.ustack_truncated = (flags & CALLSTACK_TRUNCATED) != 0;
                if pending.is_complete() {
                    if let Some(done) = self.pending.remove(&record.tid) {
                        self.emit_pending(done, out);
                    }
                }
            }
            EVENT_PERF_STK_UDATA => {
                let maybe_done = if let Some(pending) = self.pending.get_mut(&record.tid) {
                    let limit = pending.ustack_expected.unwrap_or(MAX_CALLSTACK_FRAMES);
                    for &addr in &record.args {
                        if pending.ustack_frames.len() >= limit {
                            break;
                        }
                        if addr != 0 {
                            pending.ustack_frames.push(addr);
                        }
                    }
                    pending.is_complete()
                } else {
                    false
                };
                if maybe_done {
                    if let Some(done) = self.pending.remove(&record.tid) {
                        self.emit_pending(done, out);
                    }
                }
            }
            EVENT_PERF_STK_KHDR => {
                let flags = record.args[0];
                let nframes = (record.args[1] as usize).min(MAX_CALLSTACK_FRAMES);
                let pid = self.threads_to_pids.get(&record.tid).copied();
                let pending = self
                    .pending
                    .entry(record.tid)
                    .or_insert_with(|| PendingPerfSample {
                        timestamp: record.timestamp,
                        tid: record.tid,
                        pid,
                        ..PendingPerfSample::default()
                    });
                pending.kstack_expected = Some(nframes);
                pending.kstack_truncated = (flags & CALLSTACK_TRUNCATED) != 0;
                if pending.is_complete() {
                    if let Some(done) = self.pending.remove(&record.tid) {
                        self.emit_pending(done, out);
                    }
                }
            }
            EVENT_PERF_STK_KDATA => {
                let maybe_done = if let Some(pending) = self.pending.get_mut(&record.tid) {
                    let limit = pending.kstack_expected.unwrap_or(MAX_CALLSTACK_FRAMES);
                    for &addr in &record.args {
                        if pending.kstack_frames.len() >= limit {
                            break;
                        }
                        if addr != 0 {
                            pending.kstack_frames.push(addr);
                        }
                    }
                    pending.is_complete()
                } else {
                    false
                };
                if maybe_done {
                    if let Some(done) = self.pending.remove(&record.tid) {
                        self.emit_pending(done, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn emit_pending(&self, pending: PendingPerfSample, out: &mut Vec<CallstackSample>) {
        let pid = pending
            .pid
            .or_else(|| self.threads_to_pids.get(&pending.tid).copied());
        let process = pid.and_then(|p| self.pids_to_names.get(&p).cloned());
        if !pending.kstack_frames.is_empty() {
            out.push(CallstackSample {
                timestamp: pending.timestamp,
                tid: pending.tid,
                pid,
                process: process.clone(),
                is_kernel: true,
                truncated: pending.kstack_truncated,
                frames: pending.kstack_frames,
            });
        }
        if !pending.ustack_frames.is_empty() {
            out.push(CallstackSample {
                timestamp: pending.timestamp,
                tid: pending.tid,
                pid,
                process,
                is_kernel: false,
                truncated: pending.ustack_truncated,
                frames: pending.ustack_frames,
            });
        }
    }
}

/// Format a callstack as a single folded flamegraph line (`process;outer;...;inner`).
pub fn format_folded_callstack(process_name: &str, frames: &[ResolvedCallstackFrame]) -> String {
    let mut parts = Vec::with_capacity(frames.len() + 1);
    parts.push(process_name.replace(';', ":"));
    for frame in frames.iter().rev() {
        let label = if let Some(symbol) = frame.symbol.as_deref() {
            match frame.image_name.as_deref() {
                Some(image) => format!("{symbol} ({image})"),
                None => symbol.to_string(),
            }
        } else if let Some(image) = frame.image_name.as_deref() {
            match frame.image_offset {
                Some(offset) => format!("{image}+0x{offset:x}"),
                None => image.to_string(),
            }
        } else {
            format!("0x{:x}", frame.address)
        };
        parts.push(label.replace(';', ":"));
    }
    parts.join(";")
}

/// Format a live callstack sample as multi-line human-readable text.
pub fn format_live_callstack(
    sample: &CallstackSample,
    frames: &[ResolvedCallstackFrame],
) -> String {
    let proc_label = match (sample.process.as_deref(), sample.pid) {
        (Some(name), Some(pid)) => format!("{name} [{pid}]"),
        (Some(name), None) => name.to_string(),
        (None, Some(pid)) => format!("pid {pid}"),
        (None, None) => "unknown".to_string(),
    };
    let kind = if sample.is_kernel { "kernel" } else { "user" };
    let mut out = format!(
        "{proc_label}  tid={}  ({kind}, ts={}){}",
        sample.tid,
        sample.timestamp,
        if sample.truncated { " [truncated]" } else { "" }
    );
    let image_width = frames
        .iter()
        .filter_map(|f| f.image_name.as_deref())
        .map(str::len)
        .max()
        .unwrap_or(0);
    for (idx, frame) in frames.iter().enumerate() {
        out.push('\n');
        let location = match frame.image_name.as_deref() {
            Some(image) => {
                let pos = match (
                    frame.symbol.as_deref(),
                    frame.symbol_offset,
                    frame.image_offset,
                ) {
                    (Some(sym), Some(off), _) => format!("{sym} + 0x{off:x}"),
                    (Some(sym), None, _) => sym.to_string(),
                    (None, _, Some(off)) => format!("0x{off:x}"),
                    (None, _, None) => format!("0x{:x}", frame.address),
                };
                format!("{image:<image_width$}  {pos}")
            }
            None => format!("0x{:x}", frame.address),
        };
        let suffix = if frame.is_kernel { "  (kernel)" } else { "" };
        out.push_str(&format!("    {idx:>3}  {location}{suffix}"));
    }
    out
}

fn insert_sorted_image(images: &mut Vec<LoadedImage>, image: LoadedImage) {
    let pos = images.partition_point(|existing| existing.load_address < image.load_address);
    if pos < images.len() && images[pos].load_address == image.load_address {
        images[pos] = image;
    } else {
        images.insert(pos, image);
    }
}

fn image_display_name(image: &LoadedImage) -> String {
    if let Some(path) = image.path.as_deref() {
        if let Some(name) = path.rsplit('/').next() {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    image.uuid.clone()
}

fn split_raw_v2_chunk(chunk: &[u8]) -> (Vec<ThreadMapEntry>, &[u8]) {
    let Some(header_end) = KDEBUG_RAW_VERSION_SIZE.checked_add(KDEBUG_HEADER_V2_SIZE) else {
        return (Vec::new(), &[]);
    };
    let Some(thread_count_raw) = read_u32_le(chunk, KDEBUG_RAW_VERSION_SIZE) else {
        return (Vec::new(), &[]);
    };
    let thread_count = thread_count_raw as usize;
    let Some(threadmap_bytes) = thread_count.checked_mul(KDEBUG_THREADMAP_ENTRY_SIZE) else {
        return (Vec::new(), &[]);
    };
    let Some(unaligned_end) = header_end.checked_add(threadmap_bytes) else {
        return (Vec::new(), &[]);
    };
    let aligned_end = align_up(unaligned_end, KDEBUG_V2_EVENTS_ALIGNMENT);
    let threadmap = if thread_count <= MAX_THREADMAP_ENTRIES {
        chunk
            .get(header_end..unaligned_end)
            .map(parse_threadmap)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let events = aligned_end
        .and_then(|start| chunk.get(start..))
        .unwrap_or(&[]);
    (threadmap, events)
}

fn split_raw_v3_chunk(chunk: &[u8]) -> (Vec<ThreadMapEntry>, Vec<&[u8]>) {
    // Support full trace v3 buffers containing TRACEV3_EVENTS_TAG blocks.
    let search_start = find_subslice(chunk, TRACEV3_STACKSHOT_END)
        .and_then(|pos| pos.checked_add(TRACEV3_STACKSHOT_END.len()))
        .unwrap_or(0);
    if let Some(rel_events_pos) = find_subslice(&chunk[search_start..], &TRACEV3_EVENTS_TAG) {
        let mut threadmap = Vec::new();
        if let Some(rel_tm_pos) = find_subslice(&chunk[search_start..], &TRACEV3_THREADMAP_TAG) {
            let tm_pos = search_start + rel_tm_pos;
            if tm_pos < search_start + rel_events_pos {
                if let Some(tm_size) = read_u64_le(chunk, tm_pos + TRACEV3_THREADMAP_TAG.len()) {
                    let tm_start = tm_pos + TRACEV3_THREADMAP_TAG.len() + 8;
                    if let Ok(tm_len) = usize::try_from(tm_size) {
                        if let Some(tm_end) = tm_start.checked_add(tm_len) {
                            if let Some(tm_bytes) = chunk.get(tm_start..tm_end) {
                                threadmap = parse_threadmap(tm_bytes);
                            }
                        }
                    }
                }
            }
        }

        let mut blocks = Vec::new();
        let mut cursor = search_start + rel_events_pos;
        while let Some(rel_pos) = find_subslice(&chunk[cursor..], &TRACEV3_EVENTS_TAG) {
            let tag_pos = cursor + rel_pos;
            let size_pos = tag_pos + TRACEV3_EVENTS_TAG.len();
            let Some(block_size) = read_u64_le(chunk, size_pos) else {
                break;
            };
            let Ok(block_len) = usize::try_from(block_size) else {
                break;
            };
            let Some(data_start) = size_pos.checked_add(16) else {
                break;
            };
            let Some(data_end) = data_start.checked_add(block_len) else {
                break;
            };
            let Some(block) = chunk.get(data_start..data_end) else {
                break;
            };
            blocks.push(block);
            let more_end = data_end.checked_add(TRACEV3_MORE_EVENTS.len());
            if more_end.and_then(|end| chunk.get(data_end..end)) != Some(&TRACEV3_MORE_EVENTS) {
                break;
            }
            cursor = data_end + TRACEV3_MORE_EVENTS.len();
        }
        return (threadmap, blocks);
    }

    // Fallback: live coreprofilesessiontap RAW_VERSION3 streams using v2-shaped alignment.
    let (threadmap, events) = split_raw_v2_chunk(chunk);
    let blocks = if events.is_empty() {
        Vec::new()
    } else {
        vec![events]
    };
    (threadmap, blocks)
}

fn parse_threadmap(data: &[u8]) -> Vec<ThreadMapEntry> {
    let mut entries = Vec::new();
    for raw in data.chunks_exact(KDEBUG_THREADMAP_ENTRY_SIZE) {
        if entries.len() >= MAX_THREADMAP_ENTRIES {
            break;
        }
        let Some(tid) = read_u64_le(raw, 0) else {
            break;
        };
        let Some(pid) = read_i32_le(raw, 8) else {
            break;
        };
        let process = read_cstr_lossy(&raw[12..32]);
        entries.push(ThreadMapEntry { tid, pid, process });
    }
    entries
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    let rem = value % align;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(align - rem)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_i32_le(data: &[u8], offset: usize) -> Option<i32> {
    read_u32_le(data, offset).map(|v| v as i32)
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn read_uuid_upper(data: &[u8], offset: usize) -> Option<String> {
    let bytes = data.get(offset..offset.checked_add(16)?)?;
    let mut raw = [0u8; 16];
    raw.copy_from_slice(bytes);
    Some(
        Uuid::from_bytes(raw)
            .hyphenated()
            .to_string()
            .to_ascii_uppercase(),
    )
}

fn read_cstr_lossy(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_kcdata_item(buf: &mut Vec<u8>, item_type: u32, flags: u64, payload: &[u8]) {
        buf.extend_from_slice(&item_type.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(payload);
    }

    fn build_task_snapshot(pid: i32, name: &str) -> Vec<u8> {
        let mut payload = vec![0u8; TASK_SNAPSHOT_MIN_SIZE];
        payload[84..88].copy_from_slice(&pid.to_le_bytes());
        let name_bytes = name.as_bytes();
        let copy_len = name_bytes.len().min(31);
        payload[88..88 + copy_len].copy_from_slice(&name_bytes[..copy_len]);
        payload
    }

    fn build_load_info64(load_addr: u64, uuid_bytes: [u8; 16]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(24);
        payload.extend_from_slice(&load_addr.to_le_bytes());
        payload.extend_from_slice(&uuid_bytes);
        payload
    }

    fn build_kd_buf(ts: u64, args: [u64; 4], tid: u64, debug_id: u32, cpu_id: u32) -> [u8; 64] {
        let mut rec = [0u8; 64];
        rec[0..8].copy_from_slice(&ts.to_le_bytes());
        for (i, arg) in args.iter().enumerate() {
            let start = 8 + i * 8;
            rec[start..start + 8].copy_from_slice(&arg.to_le_bytes());
        }
        rec[40..48].copy_from_slice(&tid.to_le_bytes());
        rec[48..52].copy_from_slice(&debug_id.to_le_bytes());
        rec[52..56].copy_from_slice(&cpu_id.to_le_bytes());
        rec
    }

    fn build_threadmap_entry(tid: u64, pid: i32, name: &str) -> [u8; 32] {
        let mut entry = [0u8; 32];
        entry[0..8].copy_from_slice(&tid.to_le_bytes());
        entry[8..12].copy_from_slice(&pid.to_le_bytes());
        let copy_len = name.len().min(19);
        entry[12..12 + copy_len].copy_from_slice(&name.as_bytes()[..copy_len]);
        entry
    }

    #[test]
    fn parses_kcdata_stackshot_processes_images_and_shared_cache() {
        let mut buf = Vec::new();
        push_kcdata_item(&mut buf, KCDATA_BUFFER_BEGIN_STACKSHOT, 0, &[]);

        let mut dsc = Vec::new();
        dsc.extend_from_slice(&0x1000u64.to_le_bytes());
        dsc.extend_from_slice(&[0x11; 16]);
        dsc.extend_from_slice(&0x1_8000_0000u64.to_le_bytes());
        push_kcdata_item(&mut buf, STACKSHOT_KCTYPE_SHAREDCACHE_LOADINFO, 0, &dsc);

        // Task container for pid 42
        push_kcdata_item(
            &mut buf,
            KCDATA_TYPE_CONTAINER_BEGIN,
            42,
            &STACKSHOT_KCCONTAINER_TASK.to_le_bytes(),
        );
        push_kcdata_item(
            &mut buf,
            STACKSHOT_KCTYPE_TASK_SNAPSHOT,
            0,
            &build_task_snapshot(42, "DemoApp"),
        );

        let img_uuid = [0xAA; 16];
        let arr_flags = ((KCDATA_TYPE_LIBRARY_LOADINFO64 as u64) << 32) | 1;
        push_kcdata_item(
            &mut buf,
            KCDATA_TYPE_ARRAY_PAD0,
            arr_flags,
            &build_load_info64(0x1_0000_4000, img_uuid),
        );

        // Thread container
        push_kcdata_item(
            &mut buf,
            KCDATA_TYPE_CONTAINER_BEGIN,
            777,
            &STACKSHOT_KCCONTAINER_THREAD.to_le_bytes(),
        );
        let mut th = vec![0u8; THREAD_SNAPSHOT_MIN_SIZE];
        th[0..8].copy_from_slice(&777u64.to_le_bytes());
        th[88..92].copy_from_slice(&0x04u32.to_le_bytes());
        push_kcdata_item(&mut buf, STACKSHOT_KCTYPE_THREAD_SNAPSHOT, 0, &th);
        push_kcdata_item(&mut buf, STACKSHOT_KCTYPE_THREAD_NAME, 0, b"main\0");
        let lr_flags = ((STACKSHOT_KCTYPE_USER_STACKLR64 as u64) << 32) | 2;
        let mut lrs = Vec::new();
        lrs.extend_from_slice(&0x1_0000_4200u64.to_le_bytes());
        lrs.extend_from_slice(&0x1_0000_4100u64.to_le_bytes());
        push_kcdata_item(&mut buf, KCDATA_TYPE_ARRAY_PAD0, lr_flags, &lrs);
        push_kcdata_item(&mut buf, KCDATA_TYPE_CONTAINER_END, 0, &[]);

        push_kcdata_item(&mut buf, KCDATA_TYPE_CONTAINER_END, 0, &[]);
        push_kcdata_item(&mut buf, KCDATA_TYPE_BUFFER_END, 0, &[]);

        let ss = parse_kcdata_stackshot(&buf).expect("stackshot should parse");
        assert_eq!(ss.shared_cache.as_ref().unwrap().load_address, 0x1000);
        assert_eq!(
            ss.shared_cache.as_ref().unwrap().slid_base_address,
            Some(0x1_8000_0000)
        );
        let proc_info = ss.processes.get(&42).expect("pid 42");
        assert_eq!(proc_info.name, "DemoApp");
        assert_eq!(proc_info.images.len(), 1);
        assert_eq!(proc_info.images[0].load_address, 0x1_0000_4000);
        assert_eq!(
            proc_info.images[0].uuid,
            "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA"
        );
        assert_eq!(ss.threads_to_pids.get(&777), Some(&42));
        assert_eq!(proc_info.threads[0].name.as_deref(), Some("main"));
        assert_eq!(
            proc_info.threads[0].user_frames,
            vec![0x1_0000_4200, 0x1_0000_4100]
        );
        let (found, off) = ss.find_image(Some(42), 0x1_0000_4250).unwrap();
        assert_eq!(found.uuid, "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA");
        assert_eq!(off, 0x250);
    }

    #[test]
    fn parses_raw_version2_callstacks_and_resolves_against_stackshot() {
        let mut ss_buf = Vec::new();
        push_kcdata_item(&mut ss_buf, KCDATA_BUFFER_BEGIN_STACKSHOT, 0, &[]);
        push_kcdata_item(
            &mut ss_buf,
            KCDATA_TYPE_CONTAINER_BEGIN,
            99,
            &STACKSHOT_KCCONTAINER_TASK.to_le_bytes(),
        );
        push_kcdata_item(
            &mut ss_buf,
            STACKSHOT_KCTYPE_TASK_SNAPSHOT,
            0,
            &build_task_snapshot(99, "SpringBoard"),
        );
        let arr_flags = ((KCDATA_TYPE_LIBRARY_LOADINFO64 as u64) << 32) | 1;
        push_kcdata_item(
            &mut ss_buf,
            KCDATA_TYPE_ARRAY_PAD0,
            arr_flags,
            &build_load_info64(0x1_0000_0000, [0x22; 16]),
        );
        push_kcdata_item(&mut ss_buf, KCDATA_TYPE_CONTAINER_END, 0, &[]);
        push_kcdata_item(&mut ss_buf, KCDATA_TYPE_BUFFER_END, 0, &[]);

        let mut parser = CallstackStreamParser::new();
        assert!(parser.feed_chunk(&ss_buf).is_empty());

        let mut raw_v2 = KDEBUG_RAW_VERSION2.to_le_bytes().to_vec();
        raw_v2.extend_from_slice(&2u32.to_le_bytes()); // 2 threadmap entries
        raw_v2.resize(KDEBUG_RAW_VERSION_SIZE + KDEBUG_HEADER_V2_SIZE, 0);
        raw_v2.extend_from_slice(&build_threadmap_entry(10, 1, "kernel_task"));
        raw_v2.extend_from_slice(&build_threadmap_entry(500, 99, "SpringBoard"));
        raw_v2.resize(KDEBUG_V2_EVENTS_ALIGNMENT, 0);

        raw_v2.extend_from_slice(&build_kd_buf(
            1000,
            [SAMPLER_USTACK, 1, 0, 0],
            500,
            EVENT_PERF_EVENT | 1,
            0,
        ));
        raw_v2.extend_from_slice(&build_kd_buf(
            1001,
            [0x04, 3, 0, 0],
            500,
            EVENT_PERF_STK_UHDR,
            0,
        ));
        raw_v2.extend_from_slice(&build_kd_buf(
            1002,
            [0x1_0000_0300, 0x1_0000_0200, 0x1_0000_0100, 0],
            500,
            EVENT_PERF_STK_UDATA,
            0,
        ));

        let samples = parser.feed_chunk(&raw_v2);
        assert_eq!(parser.pid_for_tid(10), Some(0)); // kernel_task normalized to pid 0
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].pid, Some(99));
        assert_eq!(samples[0].process.as_deref(), Some("SpringBoard"));
        assert!(!samples[0].is_kernel);
        assert_eq!(
            samples[0].frames,
            vec![0x1_0000_0300, 0x1_0000_0200, 0x1_0000_0100]
        );

        let resolved = parser.resolve_sample(&samples[0]);
        assert_eq!(resolved.len(), 3);
        assert_eq!(
            resolved[0].image_uuid.as_deref(),
            Some("22222222-2222-2222-2222-222222222222")
        );
        assert_eq!(resolved[0].image_offset, Some(0x300));
        assert_eq!(
            format_folded_callstack("SpringBoard", &resolved),
            "SpringBoard;22222222-2222-2222-2222-222222222222+0x100;22222222-2222-2222-2222-222222222222+0x200;22222222-2222-2222-2222-222222222222+0x300"
        );
    }

    #[test]
    fn parses_raw_version3_trace_events_and_handles_truncated_buffers_without_panic() {
        let mut v3 = KDEBUG_RAW_VERSION3.to_le_bytes().to_vec();
        v3.extend_from_slice(TRACEV3_STACKSHOT_END);
        v3.extend_from_slice(&TRACEV3_THREADMAP_TAG);
        let tm = build_threadmap_entry(88, 7, "Worker");
        v3.extend_from_slice(&(tm.len() as u64).to_le_bytes());
        v3.extend_from_slice(&tm);
        v3.extend_from_slice(&TRACEV3_EVENTS_TAG);
        let rec1 = build_kd_buf(10, [0x04, 1, 0, 0], 88, EVENT_PERF_STK_KHDR, 0);
        let rec2 = build_kd_buf(
            11,
            [0xFFFF_FFF0_0000_1234, 0, 0, 0],
            88,
            EVENT_PERF_STK_KDATA,
            0,
        );
        v3.extend_from_slice(&(128u64).to_le_bytes());
        v3.extend_from_slice(&0u64.to_le_bytes());
        v3.extend_from_slice(&rec1);
        v3.extend_from_slice(&rec2);

        let mut parser = CallstackStreamParser::new();
        let samples = parser.feed_chunk(&v3);
        assert_eq!(samples.len(), 1);
        assert!(samples[0].is_kernel);
        assert_eq!(samples[0].pid, Some(7));
        assert_eq!(samples[0].frames, vec![0xFFFF_FFF0_0000_1234]);

        // Truncated/corrupt buffers must never panic.
        assert!(parse_kcdata_stackshot(&[]).is_err());
        assert!(parse_kcdata_stackshot(&KCDATA_BUFFER_BEGIN_STACKSHOT.to_le_bytes()).is_err());
        let mut bad = KCDATA_BUFFER_BEGIN_STACKSHOT.to_le_bytes().to_vec();
        bad.extend_from_slice(&[0xFF; 12]);
        assert!(parse_kcdata_stackshot(&bad).is_err());
        let mut bad_v2 = KDEBUG_RAW_VERSION2.to_le_bytes().to_vec();
        bad_v2.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(parser.feed_chunk(&bad_v2).is_empty());
    }
}
