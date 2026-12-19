//! Instruments services – performance monitoring via DTX.
//!
//! Service names:
//!   - `com.apple.instruments.remoteserver`                      (iOS ≤13)
//!   - `com.apple.instruments.remoteserver.DVTSecureSocketProxy` (iOS 14-16)
//!   - `com.apple.instruments.dtservicehub`                      (iOS 17+ via RSD/tunnel)
//!
//! Flow:
//!   1. Connect to service via lockdown StartService
//!   2. Wrap stream in DtxConnection
//!   3. request_channel(service_name) → channel_code
//!   4. method_call(channel_code, "setConfig:", `[archived_config]`)
//!   5. method_call_async(channel_code, "start")
//!   6. Loop recv() → parse samples
//!
//! Reference: go-ios/ios/instruments/

pub mod activity_trace;
pub mod application_listing;
pub mod core_profile_session;
pub mod deviceinfo;
pub mod devicestate;
pub mod energy;
pub mod fps;
pub mod graphics;
pub mod location_simulation;
pub mod network;
pub mod notifications;
pub mod process_control;
pub mod screenshot;
pub mod stackshot;
#[cfg(test)]
mod sysmon_tests;
pub mod tap;

pub use activity_trace::{
    ActivityTraceClient, ActivityTraceDecoder, ActivityTraceEntry, ActivityTraceValue,
};
pub use application_listing::ApplicationListingClient;
pub use core_profile_session::{
    CoreProfileConfig, CoreProfileEvent, CoreProfileSessionClient, SharedCoreProfileSessionClient,
    CORE_PROFILE_SESSION_SVC,
};
pub use deviceinfo::{DeviceInfoClient, RunningProcess, SharedDeviceInfoClient};
pub use devicestate::{ConditionProfile, ConditionProfileType, DeviceStateClient};
pub use energy::EnergyMonitorClient;
pub use fps::{
    calculate_smooth, iter_frame_commit_timestamps, parse_frame_commit_timestamps, FpsSample,
    FpsWindowCalculator, MachTimeInfo,
};
pub use graphics::{GraphicsMonitorClient, SharedGraphicsMonitorClient};
pub use location_simulation::LocationSimulationClient;
pub use network::{
    ConnectionDetectionEvent, ConnectionUpdateEvent, InterfaceDetectionEvent, NetworkMonitorClient,
    NetworkMonitorConfig, NetworkMonitorEvent, SharedNetworkMonitorClient, SocketAddress,
};
pub use notifications::{NotificationClient, NotificationEvent, SharedNotificationClient};
pub use process_control::{ProcessControl, ProcessInfo};
pub use screenshot::{
    take_screenshot_dtx, take_screenshot_dtx as start_screenshot, take_screenshot_dtx_shared,
    SharedScreenshotClient,
};
pub use stackshot::{
    format_folded_callstack, format_live_callstack, is_stackshot_chunk, parse_kcdata_stackshot,
    CallstackSample, CallstackStreamParser, KdebugRecord, LoadedImage, ResolvedCallstackFrame,
    SharedCacheLoadInfo, Stackshot, StackshotError, StackshotProcess, StackshotThread,
    ThreadMapEntry, KCDATA_BUFFER_BEGIN_STACKSHOT, KDEBUG_HEADER_V2_SIZE, KDEBUG_RAW_VERSION2,
    KDEBUG_RAW_VERSION3, KDEBUG_RAW_VERSION_SIZE, KDEBUG_RECORD_SIZE, KDEBUG_THREADMAP_ENTRY_SIZE,
    KDEBUG_V2_EVENTS_ALIGNMENT,
};
pub use tap::TapClient;

// ── Service name constants ────────────────────────────────────────────────────

pub const SERVICE_LEGACY: &str = "com.apple.instruments.remoteserver";
pub const SERVICE_IOS14: &str = "com.apple.instruments.remoteserver.DVTSecureSocketProxy";
pub const SERVICE_IOS17: &str = "com.apple.instruments.dtservicehub"; // via RSD
pub const SYSMONTAP: &str = "com.apple.instruments.server.services.sysmontap";
pub const DEVICE_INFO_SVC: &str = "com.apple.instruments.server.services.deviceinfo";
pub const PROCESS_CTRL_SVC: &str = "com.apple.instruments.server.services.processcontrol";
pub const SCREENSHOT_SVC: &str = "com.apple.instruments.server.services.screenshot";
pub const APP_LISTING_SVC: &str = "com.apple.instruments.server.services.device.applictionListing";
pub const ACTIVITY_TRACE_TAP_SVC: &str = "com.apple.instruments.server.services.activitytracetap";
pub const CONDITION_INDUCER_SVC: &str = "com.apple.instruments.server.services.ConditionInducer";
pub const ENERGY_MONITOR_SVC: &str = "com.apple.xcode.debug-gauge-data-providers.Energy";
pub const GRAPHICS_MONITOR_SVC: &str = "com.apple.instruments.server.services.graphics.opengl";
pub const MOBILE_NOTIFICATIONS_SVC: &str =
    "com.apple.instruments.server.services.mobilenotifications";
pub const NETWORK_MONITOR_SVC: &str = "com.apple.instruments.server.services.networking";

// ── CPU sample types ──────────────────────────────────────────────────────────

/// A CPU usage sample from sysmontap.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CpuSample {
    pub cpu_count: u64,
    pub enabled_cpus: u64,
    pub end_mach_abs_time: u64,
    pub cpu_total_load: f64,
    pub sample_type: u64,
}

/// A memory usage sample from sysmontap.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MemSample {
    pub memory_used: u64,  // bytes
    pub memory_total: u64, // bytes
}

/// Per-process and system stats from a sysmontap snapshot.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ProcessSample {
    /// Process attribute values keyed by attribute name.
    pub processes: Vec<serde_json::Map<String, serde_json::Value>>,
    /// System CPU usage (if present in this sample).
    pub system_cpu: Option<CpuSample>,
    /// System-level attributes keyed by `sysAttrs` name (if present in this sample).
    pub system: Option<serde_json::Map<String, serde_json::Value>>,
    /// System memory summary derived from `System` attributes (if present in this sample).
    pub system_memory: Option<MemSample>,
}

// ── SysmontapConfig ───────────────────────────────────────────────────────────

/// Configuration for the sysmontap performance monitor.
pub struct SysmontapConfig {
    /// Update rate: lower = faster samples (Xcode default: 10)
    pub update_rate: i32,
    /// Report CPU usage
    pub cpu_usage: bool,
    /// Report physical memory footprint
    pub phys_footprint: bool,
    /// Sample interval in nanoseconds (500_000_000 = 0.5s)
    pub sample_interval: i64,
}

impl Default for SysmontapConfig {
    fn default() -> Self {
        Self {
            update_rate: 10,
            cpu_usage: true,
            phys_footprint: true,
            sample_interval: 500_000_000,
        }
    }
}

// ── Sysmontap client ──────────────────────────────────────────────────────────

use crate::proto::nskeyedarchiver_encode;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::services::dtx::codec::{DtxConnection, DtxError};
use crate::services::dtx::primitive_enc::archived_object;
use crate::services::dtx::shared::{DtxChannelHandle, SharedDtxConnection};
use crate::services::dtx::types::{DtxMessage, DtxPayload, NSObject};

/// Connect and start a sysmontap CPU monitoring session.
///
/// Returns an async stream of `CpuSample` / `MemSample` / `ProcessSample` values.
pub struct SysmontapService<S> {
    conn: DtxConnection<S>,
    channel_code: i32,
    sys_attr_names: Vec<String>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> SysmontapService<S> {
    /// Initialize sysmontap on an already-connected instruments stream.
    ///
    /// `sys_attrs` and `proc_attrs` are optional attribute lists from the deviceinfo service.
    /// Pass `None` to use defaults (works on iOS 17+; older iOS may need them).
    pub async fn start(
        stream: S,
        config: &SysmontapConfig,
        sys_attrs: Option<Vec<plist::Value>>,
        proc_attrs: Option<Vec<plist::Value>>,
    ) -> Result<Self, DtxError> {
        let mut conn = DtxConnection::new(stream);

        // Request sysmontap channel
        let ch = conn.request_channel(SYSMONTAP).await?;
        let sys_attr_names = plist_attr_names(sys_attrs.as_deref());

        let archived = archive_sysmontap_config(config, sys_attrs, proc_attrs);

        // setConfig:
        let cfg_resp = conn
            .method_call(ch, "setConfig:", &[archived_object(archived)])
            .await?;
        tracing::debug!(
            identifier = cfg_resp.identifier,
            "sysmontap setConfig response received"
        );

        // start (fire-and-forget)
        conn.method_call_async(ch, "start", &[]).await?;

        Ok(Self {
            conn,
            channel_code: ch,
            sys_attr_names,
        })
    }

    pub fn channel_code(&self) -> i32 {
        self.channel_code
    }

    pub fn sys_attr_names(&self) -> &[String] {
        &self.sys_attr_names
    }

    /// Receive the next CPU sample from the device.
    /// Blocks until a sample arrives.
    pub async fn next_cpu_sample(&mut self) -> Result<Option<CpuSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.conn.recv().await?)?;
            tracing::debug!(
                "next_cpu_sample: id={} ch={} expects_reply={} payload={:?}",
                msg.identifier,
                msg.channel_code,
                msg.expects_reply,
                std::mem::discriminant(&msg.payload)
            );

            // Ack if needed
            if msg.expects_reply {
                self.conn.send_ack(&msg).await?;
            }

            // Only process messages on our channel or channel -1 (sysmontap broadcasts on -1)
            if msg.channel_code != self.channel_code && msg.channel_code != -1 {
                continue;
            }

            tracing::debug!(
                "sysmontap msg ch={} payload={:?}",
                msg.channel_code,
                std::mem::discriminant(&msg.payload)
            );

            if let Some(sample) = parse_cpu_sample(&msg) {
                return Ok(Some(sample));
            }
        }
    }

    /// Receive the next system memory sample from sysmontap.
    pub async fn next_mem_sample(&mut self) -> Result<Option<MemSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.conn.recv().await?)?;
            if msg.expects_reply {
                self.conn.send_ack(&msg).await?;
            }
            if msg.channel_code != self.channel_code && msg.channel_code != -1 {
                continue;
            }
            if let Some(sample) = parse_process_snapshot(&msg, &self.sys_attr_names, &[]) {
                if let Some(mem) = sample.system_memory {
                    return Ok(Some(mem));
                }
            }
        }
    }

    /// Receive the next sysmontap snapshot (per-process, system CPU, and/or system memory).
    ///
    /// `proc_attr_names` should be the ordered list of attribute names matching
    /// the `procAttrs` config (e.g. from `DeviceInfoClient::process_attributes()`).
    /// System attributes are zipped using the `sys_attrs` passed to [`Self::start`].
    ///
    /// Standalone system-level frames carrying `SystemCPUUsage` or `System` without
    /// a `Processes` dictionary are yielded rather than dropped.
    pub async fn next_process_snapshot(
        &mut self,
        proc_attr_names: &[String],
    ) -> Result<Option<ProcessSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.conn.recv().await?)?;
            if msg.expects_reply {
                self.conn.send_ack(&msg).await?;
            }
            if msg.channel_code != self.channel_code && msg.channel_code != -1 {
                continue;
            }
            if let Some(sample) =
                parse_process_snapshot(&msg, &self.sys_attr_names, proc_attr_names)
            {
                return Ok(Some(sample));
            }
        }
    }

    /// Receive the next sysmontap snapshot using explicit `sys_attr_names` and `proc_attr_names`.
    pub async fn next_snapshot(
        &mut self,
        sys_attr_names: &[String],
        proc_attr_names: &[String],
    ) -> Result<Option<ProcessSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.conn.recv().await?)?;
            if msg.expects_reply {
                self.conn.send_ack(&msg).await?;
            }
            if msg.channel_code != self.channel_code && msg.channel_code != -1 {
                continue;
            }
            if let Some(sample) = parse_process_snapshot(&msg, sys_attr_names, proc_attr_names) {
                return Ok(Some(sample));
            }
        }
    }

    /// Stop the monitoring session.
    pub async fn stop(&mut self) -> Result<(), DtxError> {
        self.conn
            .method_call_async(self.channel_code, "stop", &[])
            .await
    }
}

/// Sysmontap performance monitor running on a multiplexed [`SharedDtxConnection`].
pub struct SharedSysmontapService {
    channel: DtxChannelHandle,
    sys_attr_names: Vec<String>,
}

impl SharedSysmontapService {
    /// Start sysmontap on a shared multiplexed Instruments DTX connection.
    pub async fn start(
        conn: &SharedDtxConnection,
        config: &SysmontapConfig,
        sys_attrs: Option<Vec<plist::Value>>,
        proc_attrs: Option<Vec<plist::Value>>,
    ) -> Result<Self, DtxError> {
        let channel = conn.request_channel(SYSMONTAP).await?;
        let sys_attr_names = plist_attr_names(sys_attrs.as_deref());
        let archived = archive_sysmontap_config(config, sys_attrs, proc_attrs);

        let cfg_resp = channel
            .method_call("setConfig:", &[archived_object(archived)])
            .await?;
        tracing::debug!(
            identifier = cfg_resp.identifier,
            "shared sysmontap setConfig response received"
        );

        channel.method_call_async("start", &[]).await?;

        Ok(Self {
            channel,
            sys_attr_names,
        })
    }

    pub fn channel_code(&self) -> i32 {
        self.channel.channel_code()
    }

    pub fn sys_attr_names(&self) -> &[String] {
        &self.sys_attr_names
    }

    pub async fn next_cpu_sample(&mut self) -> Result<Option<CpuSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.channel.recv().await?)?;
            if msg.expects_reply {
                self.channel.send_ack(&msg).await?;
            }
            if let Some(sample) = parse_cpu_sample(&msg) {
                return Ok(Some(sample));
            }
        }
    }

    pub async fn next_mem_sample(&mut self) -> Result<Option<MemSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.channel.recv().await?)?;
            if msg.expects_reply {
                self.channel.send_ack(&msg).await?;
            }
            if let Some(sample) = parse_process_snapshot(&msg, &self.sys_attr_names, &[]) {
                if let Some(mem) = sample.system_memory {
                    return Ok(Some(mem));
                }
            }
        }
    }

    pub async fn next_process_snapshot(
        &mut self,
        proc_attr_names: &[String],
    ) -> Result<Option<ProcessSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.channel.recv().await?)?;
            if msg.expects_reply {
                self.channel.send_ack(&msg).await?;
            }
            if let Some(sample) =
                parse_process_snapshot(&msg, &self.sys_attr_names, proc_attr_names)
            {
                return Ok(Some(sample));
            }
        }
    }

    pub async fn next_snapshot(
        &mut self,
        sys_attr_names: &[String],
        proc_attr_names: &[String],
    ) -> Result<Option<ProcessSample>, DtxError> {
        loop {
            let msg = checked_sysmontap_message(self.channel.recv().await?)?;
            if msg.expects_reply {
                self.channel.send_ack(&msg).await?;
            }
            if let Some(sample) = parse_process_snapshot(&msg, sys_attr_names, proc_attr_names) {
                return Ok(Some(sample));
            }
        }
    }

    pub async fn stop(&mut self) -> Result<(), DtxError> {
        self.channel.method_call_async("stop", &[]).await
    }
}

// ── Config builder ────────────────────────────────────────────────────────────

fn plist_attr_names(attrs: Option<&[plist::Value]>) -> Vec<String> {
    attrs
        .unwrap_or(&[])
        .iter()
        .filter_map(|value| value.as_string().map(ToOwned::to_owned))
        .collect()
}

fn archive_sysmontap_config(
    config: &SysmontapConfig,
    sys_attrs: Option<Vec<plist::Value>>,
    proc_attrs: Option<Vec<plist::Value>>,
) -> Vec<u8> {
    let mut config_dict = build_sysmontap_config(config);
    if let Some(attrs) = sys_attrs {
        if !attrs.is_empty() {
            config_dict.push(("sysAttrs".to_string(), plist::Value::Array(attrs)));
        }
    }
    if let Some(attrs) = proc_attrs {
        if !attrs.is_empty() {
            config_dict.push(("procAttrs".to_string(), plist::Value::Array(attrs)));
        }
    }
    nskeyedarchiver_encode::archive_dict(config_dict)
}

fn build_sysmontap_config(cfg: &SysmontapConfig) -> Vec<(String, plist::Value)> {
    vec![
        (
            "ur".to_string(),
            plist::Value::Integer(cfg.update_rate.into()),
        ),
        ("bm".to_string(), plist::Value::Integer(0.into())),
        ("cpuUsage".to_string(), plist::Value::Boolean(cfg.cpu_usage)),
        (
            "physFootprint".to_string(),
            plist::Value::Boolean(cfg.phys_footprint),
        ),
        (
            "sampleInterval".to_string(),
            plist::Value::Integer(cfg.sample_interval.into()),
        ),
    ]
}

fn checked_sysmontap_message(mut message: DtxMessage) -> Result<DtxMessage, DtxError> {
    message = crate::services::dtx::codec::checked_reply(message)?;
    if let DtxPayload::Raw(bytes) = &message.payload {
        let value = crate::proto::nskeyedarchiver::unarchive(bytes).map_err(|error| {
            DtxError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })?;
        message.payload = DtxPayload::Response(archive_value_to_nsobject(value));
    }
    Ok(message)
}

// ── Sample parser ─────────────────────────────────────────────────────────────

fn parse_cpu_sample(msg: &DtxMessage) -> Option<CpuSample> {
    // Payload is a MethodInvocation from the device with selector and args
    // The args contain an NSArray of NSDictionary with CPU stats
    let args = match &msg.payload {
        DtxPayload::MethodInvocation { args, .. } => args,
        DtxPayload::Response(NSObject::Array(arr)) => {
            return parse_from_array(arr);
        }
        DtxPayload::Raw(bytes) => match unarchive_raw_payload(bytes) {
            Some(NSObject::Array(arr)) => {
                return parse_from_array(&arr);
            }
            _ => return None,
        },
        _ => return None,
    };

    // First arg should be an NSArray of sample dicts
    for arg in args {
        if let NSObject::Array(arr) = arg {
            return parse_from_array(arr);
        }
    }
    None
}

fn parse_from_array(arr: &[NSObject]) -> Option<CpuSample> {
    // Each element is a dict; only process dicts that have SystemCPUUsage (Type=43 system data)
    for item in arr {
        if let NSObject::Dict(d) = item {
            // Skip process-only messages (no SystemCPUUsage)
            let sys_cpu = match d.get("SystemCPUUsage") {
                Some(NSObject::Dict(s)) => s,
                _ => continue,
            };
            let cpu_count = get_uint(d, "CPUCount").unwrap_or(0);
            let enabled = get_uint(d, "EnabledCPUs").unwrap_or(0);
            let end_time = get_uint(d, "EndMachAbsTime").unwrap_or(0);
            let typ = get_uint(d, "Type").unwrap_or(0);
            let cpu_load = get_float(sys_cpu, "CPU_TotalLoad").unwrap_or(0.0);

            return Some(CpuSample {
                cpu_count,
                enabled_cpus: enabled,
                end_mach_abs_time: end_time,
                cpu_total_load: cpu_load,
                sample_type: typ,
            });
        }
    }
    None
}

// ── Per-process snapshot parser ──────────────────────────────────────────────

/// Parse per-process and system data from a sysmontap message.
///
/// The sysmontap sends data as NSKeyedArchiver-encoded arrays of dicts.
/// The data list may contain one or more dicts:
///   - One with `SystemCPUUsage` (system-level CPU stats)
///   - One with `System` (system-level metrics in `sysAttrs` order, or a dictionary)
///   - One with `Processes` (per-process data, keyed by PID)
///
/// The `Processes` dict maps PID (as string key) -> Array of values
/// in the same order as the `procAttrs` config.
fn parse_process_snapshot(
    msg: &DtxMessage,
    sys_attr_names: &[String],
    attr_names: &[String],
) -> Option<ProcessSample> {
    match &msg.payload {
        DtxPayload::MethodInvocation { args, .. } => {
            for arg in args {
                match arg {
                    NSObject::Array(arr) => {
                        if let Some(sample) =
                            parse_process_from_array(arr, sys_attr_names, attr_names)
                        {
                            return Some(sample);
                        }
                    }
                    NSObject::Dict(d) => {
                        if let Some(sample) = parse_process_from_array(
                            std::slice::from_ref(&NSObject::Dict(d.clone())),
                            sys_attr_names,
                            attr_names,
                        ) {
                            return Some(sample);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        DtxPayload::Response(NSObject::Array(arr)) => {
            parse_process_from_array(arr, sys_attr_names, attr_names)
        }
        DtxPayload::Response(NSObject::Dict(d)) => {
            // Some iOS versions wrap in a single dict
            parse_process_from_array(&[NSObject::Dict(d.clone())], sys_attr_names, attr_names)
        }
        DtxPayload::Raw(bytes) => match unarchive_raw_payload(bytes) {
            Some(NSObject::Array(arr)) => {
                parse_process_from_array(&arr, sys_attr_names, attr_names)
            }
            Some(NSObject::Dict(d)) => {
                parse_process_from_array(&[NSObject::Dict(d)], sys_attr_names, attr_names)
            }
            _ => None,
        },
        DtxPayload::RawWithAux { payload, aux } => {
            // Try aux args first (process data may come via auxiliary)
            for arg in aux {
                if let NSObject::Array(arr) = arg {
                    if let Some(sample) = parse_process_from_array(arr, sys_attr_names, attr_names)
                    {
                        return Some(sample);
                    }
                }
            }
            // Fall back to payload
            match unarchive_raw_payload(payload) {
                Some(NSObject::Array(arr)) => {
                    parse_process_from_array(&arr, sys_attr_names, attr_names)
                }
                Some(NSObject::Dict(d)) => {
                    parse_process_from_array(&[NSObject::Dict(d)], sys_attr_names, attr_names)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

const DEFAULT_IOS_VM_PAGE_SIZE: u64 = 16_384;

fn parse_process_from_array(
    arr: &[NSObject],
    sys_attr_names: &[String],
    attr_names: &[String],
) -> Option<ProcessSample> {
    // The array may contain multiple dicts carrying `Processes`, `SystemCPUUsage`,
    // and/or `System` metrics (either together or as standalone packets).
    let mut processes = Vec::new();
    let mut system_cpu = None;
    let mut system_map = serde_json::Map::new();

    for item in arr {
        if let NSObject::Dict(d) = item {
            // Extract system CPU if present
            if system_cpu.is_none() {
                if let Some(NSObject::Dict(sys_cpu)) = d.get("SystemCPUUsage") {
                    system_cpu = Some(CpuSample {
                        cpu_count: get_uint(d, "CPUCount").unwrap_or(0),
                        enabled_cpus: get_uint(d, "EnabledCPUs").unwrap_or(0),
                        end_mach_abs_time: get_uint(d, "EndMachAbsTime").unwrap_or(0),
                        cpu_total_load: get_float(sys_cpu, "CPU_TotalLoad").unwrap_or(0.0),
                        sample_type: get_uint(d, "Type").unwrap_or(0),
                    });
                }
            }

            // Extract system-level attributes: look for "System" key
            // (either an NSArray aligned with `sysAttrs` or an NSDictionary)
            match d.get("System") {
                Some(NSObject::Array(vals)) if !vals.is_empty() => {
                    for (i, val) in vals.iter().enumerate() {
                        let key = sys_attr_names
                            .get(i)
                            .cloned()
                            .unwrap_or_else(|| format!("sys_attr_{i}"));
                        system_map.insert(key, nsobject_to_json(val));
                    }
                    if !system_map.contains_key("vmPageSize") {
                        if let Some(page_size) = get_uint(d, "vmPageSize") {
                            system_map.insert("vmPageSize".to_string(), page_size.into());
                        }
                    }
                }
                Some(NSObject::Dict(sys_dict)) if !sys_dict.is_empty() => {
                    for (k, val) in sys_dict {
                        system_map.insert(k.clone(), nsobject_to_json(val));
                    }
                    if !system_map.contains_key("vmPageSize") {
                        if let Some(page_size) = get_uint(d, "vmPageSize") {
                            system_map.insert("vmPageSize".to_string(), page_size.into());
                        }
                    }
                }
                _ => {}
            }

            // Extract per-process data: look for "Processes" key
            // The value is a dict of PID → Array(values matching procAttrs order)
            if let Some(NSObject::Dict(processes_dict)) = d.get("Processes") {
                for (_pid_key, values) in processes_dict {
                    if let NSObject::Array(vals) = values {
                        let mut proc_map = serde_json::Map::new();
                        for (i, val) in vals.iter().enumerate() {
                            let key = attr_names
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| format!("attr_{i}"));
                            proc_map.insert(key, nsobject_to_json(val));
                        }
                        processes.push(proc_map);
                    }
                }
            }
        }
    }

    let system = (!system_map.is_empty()).then_some(system_map);
    let system_memory = system.as_ref().and_then(parse_mem_sample);

    if !processes.is_empty() || system_cpu.is_some() || system.is_some() || system_memory.is_some()
    {
        Some(ProcessSample {
            processes,
            system_cpu,
            system,
            system_memory,
        })
    } else {
        None
    }
}

fn parse_mem_sample(system: &serde_json::Map<String, serde_json::Value>) -> Option<MemSample> {
    let direct_used = json_u64(system, "memoryUsed").or_else(|| json_u64(system, "memory_used"));
    let direct_total = json_u64(system, "memoryTotal").or_else(|| json_u64(system, "memory_total"));
    if direct_used.is_some() || direct_total.is_some() {
        return Some(MemSample {
            memory_used: direct_used.unwrap_or(0),
            memory_total: direct_total.unwrap_or(0),
        });
    }

    let page_size = json_u64(system, "vmPageSize")
        .filter(|&size| size > 0)
        .unwrap_or(DEFAULT_IOS_VM_PAGE_SIZE);

    let free_pages = json_u64(system, "vmFreeCount");
    let used_pages = if let Some(used) = json_u64(system, "vmUsedCount") {
        Some(used)
    } else {
        let active = json_u64(system, "vmActiveCount");
        let inactive = json_u64(system, "vmInactiveCount");
        let wire = json_u64(system, "vmWireCount");
        let compressor = json_u64(system, "vmCompressorPageCount");
        if active.is_some() || inactive.is_some() {
            Some(
                active
                    .unwrap_or(0)
                    .saturating_add(inactive.unwrap_or(0))
                    .saturating_add(wire.unwrap_or(0))
                    .saturating_add(compressor.unwrap_or(0)),
            )
        } else {
            let int_pages = json_u64(system, "vmIntPageCount");
            let ext_pages = json_u64(system, "vmExtPageCount");
            if int_pages.is_some() || ext_pages.is_some() || wire.is_some() {
                Some(
                    int_pages
                        .unwrap_or(0)
                        .saturating_add(ext_pages.unwrap_or(0))
                        .saturating_add(wire.unwrap_or(0)),
                )
            } else {
                None
            }
        }
    };

    // On Darwin/iOS sysmontap, `physMemSize` is reported in VM pages (equal to
    // `vmUsedCount + vmFreeCount`, e.g. 489,953 pages = ~7.48 GiB on 8 GB iOS 27).
    // Convert page-count values to bytes while still accepting pre-scaled byte
    // values if a platform ever reports `>= 64 MiB` directly.
    const PAGE_COUNT_VS_BYTES_THRESHOLD: u64 = 64 * 1024 * 1024;
    let phys_mem_bytes = json_u64(system, "physMemSize")
        .or_else(|| json_u64(system, "vmPhysicalMemory"))
        .map(|raw| {
            if raw < PAGE_COUNT_VS_BYTES_THRESHOLD {
                raw.saturating_mul(page_size)
            } else {
                raw
            }
        });

    if used_pages.is_none() && free_pages.is_none() && phys_mem_bytes.is_none() {
        return None;
    }

    let used = used_pages.unwrap_or(0);
    let memory_used = used.saturating_mul(page_size);
    let memory_total = if let Some(total) = phys_mem_bytes {
        total
    } else if let Some(free) = free_pages {
        used.saturating_add(free).saturating_mul(page_size)
    } else {
        0
    };

    Some(MemSample {
        memory_used,
        memory_total,
    })
}

fn json_u64(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<u64> {
    let value = map.get(key)?;
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
        .or_else(|| {
            value
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v.round() as u64)
        })
}

fn get_uint(d: &indexmap::IndexMap<String, NSObject>, key: &str) -> Option<u64> {
    match d.get(key) {
        Some(NSObject::Uint(n)) => Some(*n),
        Some(NSObject::Int(n)) if *n >= 0 => Some(*n as u64),
        _ => None,
    }
}

fn get_float(d: &indexmap::IndexMap<String, NSObject>, key: &str) -> Option<f64> {
    match d.get(key) {
        Some(NSObject::Double(f)) => Some(*f),
        Some(NSObject::Int(n)) => Some(*n as f64),
        Some(NSObject::Uint(n)) => Some(*n as f64),
        _ => None,
    }
}

pub(crate) fn archive_value_to_nsobject(
    value: crate::proto::nskeyedarchiver::ArchiveValue,
) -> NSObject {
    use crate::proto::nskeyedarchiver::ArchiveValue;

    match value {
        ArchiveValue::Null => NSObject::Null,
        ArchiveValue::Bool(value) => NSObject::Bool(value),
        ArchiveValue::Int(value) => NSObject::Int(value),
        ArchiveValue::Uint(value) => NSObject::Uint(value),
        ArchiveValue::Float(value) => NSObject::Double(value),
        ArchiveValue::String(value) => NSObject::String(value),
        ArchiveValue::Data(value) => NSObject::Data(value),
        ArchiveValue::Array(values) => {
            NSObject::Array(values.into_iter().map(archive_value_to_nsobject).collect())
        }
        ArchiveValue::Dict(dict) => NSObject::Dict(
            dict.into_iter()
                .map(|(key, value)| (key, archive_value_to_nsobject(value)))
                .collect(),
        ),
        ArchiveValue::Unknown(name) => NSObject::String(format!("<{name}>")),
    }
}

pub(crate) fn unarchive_raw_payload(payload: &bytes::Bytes) -> Option<NSObject> {
    crate::proto::nskeyedarchiver::unarchive(payload)
        .ok()
        .map(archive_value_to_nsobject)
}

pub(crate) fn nsobject_to_json(value: &NSObject) -> serde_json::Value {
    use serde_json::{Map, Number, Value};

    match value {
        NSObject::Int(value) => Value::from(*value),
        NSObject::Uint(value) => Value::from(*value),
        NSObject::Double(value) => Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        NSObject::Bool(value) => Value::Bool(*value),
        NSObject::String(value) => Value::String(value.clone()),
        NSObject::Data(value) => Value::String(
            value
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        ),
        NSObject::Array(values) => Value::Array(values.iter().map(nsobject_to_json).collect()),
        NSObject::Dict(dict) => Value::Object(
            dict.iter()
                .map(|(key, value)| (key.clone(), nsobject_to_json(value)))
                .collect::<Map<_, _>>(),
        ),
        NSObject::Null => Value::Null,
    }
}
