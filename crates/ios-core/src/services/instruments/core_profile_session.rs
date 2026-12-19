use bytes::Bytes;
use plist::{Dictionary, Uid, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{timeout, Duration};

use super::{unarchive_raw_payload, MachTimeInfo, DEVICE_INFO_SVC};
use crate::services::dtx::codec::{DtxConnection, DtxError};
use crate::services::dtx::primitive_enc::archived_object;
use crate::services::dtx::shared::{DtxChannelHandle, SharedDtxConnection};
use crate::services::dtx::types::{DtxPayload, NSObject};

pub const CORE_PROFILE_SESSION_SVC: &str =
    "com.apple.instruments.server.services.coreprofilesessiontap";

#[derive(Debug, Clone)]
pub struct CoreProfileConfig {
    pub update_rate: i64,
    pub recording_priority: i64,
    pub buffer_mode: Option<i64>,
    pub kind: i64,
    pub filters: Vec<u32>,
    pub callstack_depth: Option<i64>,
    pub actions: Option<Vec<Vec<i64>>>,
    pub uuid: String,
    pub sample_interval_ns: Option<u64>,
    pub thread_state_filter: Option<Vec<i64>>,
}

impl CoreProfileConfig {
    /// Full kdebug CoreProfile preset capturing all kdebug classes (`u32::MAX`)
    /// with 128-frame callstack depth and default trigger actions.
    ///
    /// Prefer [`Self::lightweight_fps`] when only FPS / frame-commit timestamps are needed,
    /// to avoid full kdebug and callstack capture overhead on the device.
    pub fn fps_defaults() -> Self {
        Self {
            update_rate: 500,
            recording_priority: 100,
            buffer_mode: Some(0),
            kind: 3,
            filters: vec![u32::MAX],
            callstack_depth: Some(128),
            actions: Some(vec![vec![3], vec![0], vec![2], vec![1, 1, 0]]),
            uuid: default_config_uuid(),
            sample_interval_ns: None,
            thread_state_filter: None,
        }
    }

    /// Lightweight CoreProfile preset for FPS-only collection without callstack capture.
    ///
    /// Filters strictly to the
    /// frame-commit kdebug codes (`630784000`, `833617920`, `830472456`), disables
    /// callstack capture (`callstack_depth: None`) and extra trigger actions, and uses
    /// low `recording_priority: 10`.
    pub fn lightweight_fps() -> Self {
        Self {
            update_rate: 500,
            recording_priority: 10,
            buffer_mode: None,
            kind: 3,
            filters: vec![630_784_000, 833_617_920, 830_472_456],
            callstack_depth: None,
            actions: None,
            uuid: default_config_uuid().to_uppercase(),
            sample_interval_ns: None,
            thread_state_filter: None,
        }
    }

    /// Time Profiler timer-trigger preset sampling user callstacks every `interval_ns`
    /// nanoseconds (`"tk": 1`, `"si": interval_ns`, `"ta": [[1, 1, 0]]`, `"csd": 128`,
    /// `"ur": 100`), optionally including waiting threads (`"tsf": [0x10001]`).
    ///
    /// Also includes the companion `DBG_TRACE` + `DBG_DYLD` kdebug trigger used by
    /// upstream `callstacks-live` to track thread/process names and dynamic image loads.
    pub fn time_profiler(interval_ns: u64, waiting_threads: bool) -> Self {
        Self {
            update_rate: 100,
            recording_priority: 100,
            buffer_mode: Some(0),
            kind: 1,
            filters: vec![0x07FF_0000, (0x1F << 24) | 0x00FF_0000],
            callstack_depth: Some(128),
            actions: Some(vec![vec![1, 1, 0]]),
            uuid: default_config_uuid(),
            sample_interval_ns: Some(interval_ns),
            thread_state_filter: waiting_threads.then(|| vec![0x10001]),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CoreProfileEvent {
    Notice(NSObject),
    RawChunk(Bytes),
}

pub const STACKSHOT_SHARED_CACHE_KEY: &str = "shared_cache_dyld_load_info";

/// Resolve `shared_cache_dyld_load_info` for a task inside a stackshot dictionary.
///
/// iOS 17.1+ / iOS 27 stackshots store `shared_cache_dyld_load_info` per task inside
/// `task_snapshots[pid]` and carry no top-level `shared_cache_dyld_load_info`.
/// Older stackshots store `shared_cache_dyld_load_info` at the top-level stackshot
/// dictionary (or under `kcdata_stackshot`). This helper resolves the task-level
/// entry first and falls back to the top-level stackshot dictionary.
pub fn resolve_stackshot_task_shared_cache<'a>(
    stackshot: &'a NSObject,
    task: &'a NSObject,
) -> Option<&'a NSObject> {
    if let NSObject::Dict(task_dict) = task {
        if let Some(info) = task_dict.get(STACKSHOT_SHARED_CACHE_KEY) {
            return Some(info);
        }
    }
    if let NSObject::Dict(stackshot_dict) = stackshot {
        if let Some(info) = stackshot_dict.get(STACKSHOT_SHARED_CACHE_KEY) {
            return Some(info);
        }
        if let Some(NSObject::Dict(kcdata)) = stackshot_dict.get("kcdata_stackshot") {
            if let Some(info) = kcdata.get(STACKSHOT_SHARED_CACHE_KEY) {
                return Some(info);
            }
        }
    }
    None
}

pub struct CoreProfileSessionClient<S> {
    conn: DtxConnection<S>,
    device_info_channel: i32,
    core_profile_channel: i32,
    mach_time_info: MachTimeInfo,
    pending_event: Option<CoreProfileEvent>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> CoreProfileSessionClient<S> {
    pub async fn connect(stream: S) -> Result<Self, DtxError> {
        let mut conn = DtxConnection::new(stream);
        let device_info_channel = conn.request_channel(DEVICE_INFO_SVC).await?;
        let core_profile_channel = conn.request_channel(CORE_PROFILE_SESSION_SVC).await?;
        let mach_time_info = request_mach_time_info(&mut conn, device_info_channel).await?;

        Ok(Self {
            conn,
            device_info_channel,
            core_profile_channel,
            mach_time_info,
            pending_event: None,
        })
    }

    pub fn mach_time_info(&self) -> &MachTimeInfo {
        &self.mach_time_info
    }

    pub fn device_info_channel(&self) -> i32 {
        self.device_info_channel
    }

    pub fn core_profile_channel(&self) -> i32 {
        self.core_profile_channel
    }

    pub async fn start(&mut self, config: &CoreProfileConfig) -> Result<(), DtxError> {
        let archived = archive_core_profile_config(config);
        self.conn
            .method_call_async(
                self.core_profile_channel,
                "setConfig:",
                &[archived_object(archived)],
            )
            .await?;
        self.conn
            .method_call_async(self.core_profile_channel, "start", &[])
            .await?;

        match timeout(Duration::from_millis(500), self.recv_next_event()).await {
            Ok(Ok(event)) => {
                self.pending_event = Some(event);
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(_) if self.conn.is_usable() => Ok(()),
            Err(elapsed) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, elapsed).into()),
        }
    }

    /// Tracks wire progress while a DTX operation is pending.
    pub fn operation_progress(&self) -> crate::services::dtx::codec::DtxOperationProgress {
        self.conn.operation_progress()
    }

    pub async fn next_event(&mut self) -> Result<CoreProfileEvent, DtxError> {
        loop {
            if let Some(event) = self.next_event_step().await? {
                return Ok(event);
            }
        }
    }

    /// Receive one DTX message, returning None when it is not a profile event.
    pub async fn next_event_step(&mut self) -> Result<Option<CoreProfileEvent>, DtxError> {
        if let Some(event) = self.pending_event.take() {
            return Ok(Some(event));
        }
        self.recv_event_step().await
    }

    pub async fn stop(&mut self) -> Result<(), DtxError> {
        self.conn
            .method_call_async(self.core_profile_channel, "stop", &[])
            .await
    }

    /// Send stop and wait for a `k = 5` notice on this profile channel.
    ///
    /// This notice followed stop on the tested iOS 14 device. It does not
    /// establish that every device or every recording resource is released.
    /// Callers should bound the entire operation with their cleanup deadline.
    pub async fn stop_and_wait_for_end_notice(&mut self) -> Result<(), DtxError> {
        // A start-time event predates this stop and cannot acknowledge it.
        let _ = self.pending_event.take();
        self.stop().await?;
        loop {
            if let Some((channel, CoreProfileEvent::Notice(NSObject::Dict(dict)))) =
                self.recv_event_step_with_channel().await?
            {
                if channel == self.core_profile_channel
                    && matches!(dict.get("k"), Some(NSObject::Int(5) | NSObject::Uint(5)))
                {
                    return Ok(());
                }
            }
        }
    }

    async fn recv_next_event(&mut self) -> Result<CoreProfileEvent, DtxError> {
        loop {
            if let Some(event) = self.recv_event_step().await? {
                return Ok(event);
            }
        }
    }

    async fn recv_event_step(&mut self) -> Result<Option<CoreProfileEvent>, DtxError> {
        Ok(self
            .recv_event_step_with_channel()
            .await?
            .map(|(_, event)| event))
    }

    async fn recv_event_step_with_channel(
        &mut self,
    ) -> Result<Option<(i32, CoreProfileEvent)>, DtxError> {
        let msg = crate::services::dtx::codec::checked_reply(self.conn.recv().await?)?;
        // A queued message may not read the transport, but its acknowledgement
        // must still complete before a caller can safely cancel this step.
        self.conn.mark_message_progress();
        if msg.expects_reply {
            self.conn.send_ack(&msg).await?;
        }
        if !is_core_profile_live_channel(msg.channel_code, self.core_profile_channel) {
            return Ok(None);
        }
        let channel = msg.channel_code;
        Ok(decode_core_profile_payload(msg.payload)?.map(|event| (channel, event)))
    }
}

/// CoreProfile session client running on a multiplexed [`SharedDtxConnection`].
pub struct SharedCoreProfileSessionClient {
    _device_info_channel: DtxChannelHandle,
    core_profile_channel: DtxChannelHandle,
    mach_time_info: MachTimeInfo,
    pending_event: Option<CoreProfileEvent>,
}

impl SharedCoreProfileSessionClient {
    pub async fn connect(conn: &SharedDtxConnection) -> Result<Self, DtxError> {
        let device_info_channel = conn.request_channel(DEVICE_INFO_SVC).await?;
        let core_profile_channel = conn.request_channel(CORE_PROFILE_SESSION_SVC).await?;
        let response = device_info_channel.method_call("machTimeInfo", &[]).await?;
        let mach_time_info = super::deviceinfo::parse_mach_time_info_payload(response.payload)?;

        Ok(Self {
            _device_info_channel: device_info_channel,
            core_profile_channel,
            mach_time_info,
            pending_event: None,
        })
    }

    pub fn mach_time_info(&self) -> &MachTimeInfo {
        &self.mach_time_info
    }

    pub fn device_info_channel(&self) -> i32 {
        self._device_info_channel.channel_code()
    }

    pub fn core_profile_channel(&self) -> i32 {
        self.core_profile_channel.channel_code()
    }

    pub async fn start(&mut self, config: &CoreProfileConfig) -> Result<(), DtxError> {
        let archived = archive_core_profile_config(config);
        self.core_profile_channel
            .method_call_async("setConfig:", &[archived_object(archived)])
            .await?;
        self.core_profile_channel
            .method_call_async("start", &[])
            .await?;

        match timeout(Duration::from_millis(500), self.recv_next_event()).await {
            Ok(Ok(event)) => {
                self.pending_event = Some(event);
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(_) if self.core_profile_channel.is_usable() => Ok(()),
            Err(elapsed) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, elapsed).into()),
        }
    }

    pub async fn next_event(&mut self) -> Result<CoreProfileEvent, DtxError> {
        loop {
            if let Some(event) = self.next_event_step().await? {
                return Ok(event);
            }
        }
    }

    pub async fn next_event_step(&mut self) -> Result<Option<CoreProfileEvent>, DtxError> {
        if let Some(event) = self.pending_event.take() {
            return Ok(Some(event));
        }
        self.recv_event_step().await
    }

    pub async fn stop(&mut self) -> Result<(), DtxError> {
        self.core_profile_channel
            .method_call_async("stop", &[])
            .await
    }

    pub async fn stop_and_wait_for_end_notice(&mut self) -> Result<(), DtxError> {
        let _ = self.pending_event.take();
        self.stop().await?;
        loop {
            if let Some(CoreProfileEvent::Notice(NSObject::Dict(dict))) =
                self.recv_event_step().await?
            {
                if matches!(dict.get("k"), Some(NSObject::Int(5) | NSObject::Uint(5))) {
                    return Ok(());
                }
            }
        }
    }

    async fn recv_next_event(&mut self) -> Result<CoreProfileEvent, DtxError> {
        loop {
            if let Some(event) = self.recv_event_step().await? {
                return Ok(event);
            }
        }
    }

    async fn recv_event_step(&mut self) -> Result<Option<CoreProfileEvent>, DtxError> {
        let msg =
            crate::services::dtx::codec::checked_reply(self.core_profile_channel.recv().await?)?;
        if msg.expects_reply {
            self.core_profile_channel.send_ack(&msg).await?;
        }
        decode_core_profile_payload(msg.payload)
    }
}

async fn request_mach_time_info<S: AsyncRead + AsyncWrite + Unpin + Send>(
    conn: &mut DtxConnection<S>,
    channel_code: i32,
) -> Result<MachTimeInfo, DtxError> {
    let response = conn.method_call(channel_code, "machTimeInfo", &[]).await?;
    let values = match response.payload {
        DtxPayload::Response(NSObject::Array(values)) => values,
        DtxPayload::MethodInvocation { args, .. } => args
            .into_iter()
            .find_map(|arg| match arg {
                NSObject::Array(values) => Some(values),
                _ => None,
            })
            .ok_or_else(|| {
                DtxError::Protocol("machTimeInfo response did not contain an array".into())
            })?,
        other => {
            return Err(DtxError::Protocol(format!(
                "unexpected machTimeInfo payload: {other:?}"
            )))
        }
    };

    if values.len() < 3 {
        return Err(DtxError::Protocol(
            "machTimeInfo response did not contain three values".into(),
        ));
    }

    let numer = nsobject_as_u64(&values[1])
        .ok_or_else(|| DtxError::Protocol("machTimeInfo numer was not an integer".into()))?;
    let denom = nsobject_as_u64(&values[2])
        .ok_or_else(|| DtxError::Protocol("machTimeInfo denom was not an integer".into()))?;

    Ok(MachTimeInfo { numer, denom })
}

#[cfg(test)]
fn build_config_dict(config: &CoreProfileConfig) -> Vec<(String, plist::Value)> {
    let mut trigger = plist::dictionary::Dictionary::new();
    if let Some(callstack_depth) = config.callstack_depth {
        trigger.insert(
            "csd".to_string(),
            plist::Value::Integer(callstack_depth.into()),
        );
    }
    if let Some(interval_ns) = config.sample_interval_ns {
        trigger.insert("si".to_string(), plist::Value::Integer(interval_ns.into()));
    }
    if let Some(tsf) = &config.thread_state_filter {
        trigger.insert(
            "tsf".to_string(),
            plist::Value::Array(
                tsf.iter()
                    .map(|value| plist::Value::Integer((*value).into()))
                    .collect(),
            ),
        );
    }
    if config.kind != 1 {
        trigger.insert(
            "kdf2".to_string(),
            plist::Value::Array(
                config
                    .filters
                    .iter()
                    .map(|value| plist::Value::Integer((*value as i64).into()))
                    .collect(),
            ),
        );
    }
    if let Some(actions) = &config.actions {
        trigger.insert(
            "ta".to_string(),
            plist::Value::Array(
                actions
                    .iter()
                    .map(|group| {
                        plist::Value::Array(
                            group
                                .iter()
                                .map(|value| plist::Value::Integer((*value).into()))
                                .collect(),
                        )
                    })
                    .collect(),
            ),
        );
    }
    trigger.insert("tk".to_string(), plist::Value::Integer(config.kind.into()));
    trigger.insert(
        "uuid".to_string(),
        plist::Value::String(config.uuid.clone()),
    );

    let mut triggers = vec![plist::Value::Dictionary(trigger)];
    if config.kind == 1 && !config.filters.is_empty() {
        let mut kdebug_trigger = plist::dictionary::Dictionary::new();
        kdebug_trigger.insert(
            "kdf2".to_string(),
            plist::Value::Array(
                config
                    .filters
                    .iter()
                    .map(|value| plist::Value::Integer((*value as i64).into()))
                    .collect(),
            ),
        );
        kdebug_trigger.insert(
            "ta".to_string(),
            plist::Value::Array(vec![
                plist::Value::Array(vec![plist::Value::Integer(0.into())]),
                plist::Value::Array(vec![plist::Value::Integer(2.into())]),
            ]),
        );
        kdebug_trigger.insert("tk".to_string(), plist::Value::Integer(3.into()));
        kdebug_trigger.insert(
            "uuid".to_string(),
            plist::Value::String(default_config_uuid()),
        );
        triggers.push(plist::Value::Dictionary(kdebug_trigger));
    }

    let mut dict = vec![("tc".to_string(), plist::Value::Array(triggers))];
    dict.push((
        "rp".to_string(),
        plist::Value::Integer(config.recording_priority.into()),
    ));
    if let Some(buffer_mode) = config.buffer_mode {
        dict.push(("bm".to_string(), plist::Value::Integer(buffer_mode.into())));
    }
    dict.push((
        "ur".to_string(),
        plist::Value::Integer(config.update_rate.into()),
    ));

    dict
}

fn is_core_profile_live_channel(channel_code: i32, core_profile_channel: i32) -> bool {
    channel_code == core_profile_channel || channel_code == -1
}

#[derive(Clone)]
enum ConfigArchiveValue {
    Integer(i64),
    String(String),
    Array(Vec<ConfigArchiveValue>),
    Set(Vec<ConfigArchiveValue>),
    Dict(Vec<(String, ConfigArchiveValue)>),
}

fn archive_core_profile_config(config: &CoreProfileConfig) -> Vec<u8> {
    let mut trigger = Vec::new();
    if let Some(callstack_depth) = config.callstack_depth {
        trigger.push((
            "csd".to_string(),
            ConfigArchiveValue::Integer(callstack_depth),
        ));
    }
    if let Some(interval_ns) = config.sample_interval_ns {
        trigger.push((
            "si".to_string(),
            ConfigArchiveValue::Integer(i64::try_from(interval_ns).unwrap_or(i64::MAX)),
        ));
    }
    if let Some(tsf) = &config.thread_state_filter {
        trigger.push((
            "tsf".to_string(),
            ConfigArchiveValue::Array(
                tsf.iter()
                    .copied()
                    .map(ConfigArchiveValue::Integer)
                    .collect(),
            ),
        ));
    }
    if config.kind != 1 {
        trigger.push((
            "kdf2".to_string(),
            ConfigArchiveValue::Set(
                config
                    .filters
                    .iter()
                    .map(|value| ConfigArchiveValue::Integer(*value as i64))
                    .collect(),
            ),
        ));
    }
    if let Some(actions) = &config.actions {
        trigger.push((
            "ta".to_string(),
            ConfigArchiveValue::Array(
                actions
                    .iter()
                    .map(|group| {
                        ConfigArchiveValue::Array(
                            group
                                .iter()
                                .map(|value| ConfigArchiveValue::Integer(*value))
                                .collect(),
                        )
                    })
                    .collect(),
            ),
        ));
    }
    trigger.push(("tk".to_string(), ConfigArchiveValue::Integer(config.kind)));
    trigger.push((
        "uuid".to_string(),
        ConfigArchiveValue::String(config.uuid.clone()),
    ));

    let mut triggers = vec![ConfigArchiveValue::Dict(trigger)];
    if config.kind == 1 && !config.filters.is_empty() {
        let kdebug_trigger = vec![
            (
                "kdf2".to_string(),
                ConfigArchiveValue::Set(
                    config
                        .filters
                        .iter()
                        .map(|value| ConfigArchiveValue::Integer(*value as i64))
                        .collect(),
                ),
            ),
            (
                "ta".to_string(),
                ConfigArchiveValue::Array(vec![
                    ConfigArchiveValue::Array(vec![ConfigArchiveValue::Integer(0)]),
                    ConfigArchiveValue::Array(vec![ConfigArchiveValue::Integer(2)]),
                ]),
            ),
            ("tk".to_string(), ConfigArchiveValue::Integer(3)),
            (
                "uuid".to_string(),
                ConfigArchiveValue::String(default_config_uuid()),
            ),
        ];
        triggers.push(ConfigArchiveValue::Dict(kdebug_trigger));
    }

    let mut root = vec![
        ("tc".to_string(), ConfigArchiveValue::Array(triggers)),
        (
            "rp".to_string(),
            ConfigArchiveValue::Integer(config.recording_priority),
        ),
    ];
    if let Some(buffer_mode) = config.buffer_mode {
        root.push(("bm".to_string(), ConfigArchiveValue::Integer(buffer_mode)));
    }
    root.push((
        "ur".to_string(),
        ConfigArchiveValue::Integer(config.update_rate),
    ));

    let mut objects = vec![Value::String("$null".to_string())];
    let root_uid = archive_config_value_into(ConfigArchiveValue::Dict(root), &mut objects);
    let root_doc = build_keyed_archive(root_uid, objects);

    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &root_doc)
        .expect("core profile config encoding must serialize");
    buf
}

fn archive_config_value_into(value: ConfigArchiveValue, objects: &mut Vec<Value>) -> Value {
    match value {
        ConfigArchiveValue::Integer(value) => push_object(Value::Integer(value.into()), objects),
        ConfigArchiveValue::String(value) => push_object(Value::String(value), objects),
        ConfigArchiveValue::Array(values) => archive_ns_collection_into(values, "NSArray", objects),
        ConfigArchiveValue::Set(values) => archive_ns_collection_into(values, "NSSet", objects),
        ConfigArchiveValue::Dict(pairs) => archive_ns_dict_into(&pairs, objects),
    }
}

fn archive_ns_collection_into(
    values: Vec<ConfigArchiveValue>,
    class_name: &str,
    objects: &mut Vec<Value>,
) -> Value {
    let item_uids: Vec<Value> = values
        .into_iter()
        .map(|value| archive_config_value_into(value, objects))
        .collect();

    let object_idx = objects.len();
    let class_idx = object_idx + 1;

    let mut object = Dictionary::new();
    object.insert("$class".to_string(), Value::Uid(Uid::new(class_idx as u64)));
    object.insert("NS.objects".to_string(), Value::Array(item_uids));
    objects.push(Value::Dictionary(object));
    objects.push(class_descriptor(class_name, &[class_name, "NSObject"]));

    Value::Uid(Uid::new(object_idx as u64))
}

fn archive_ns_dict_into(pairs: &[(String, ConfigArchiveValue)], objects: &mut Vec<Value>) -> Value {
    let object_idx = objects.len();
    objects.push(Value::Boolean(false));

    let mut key_uids = Vec::new();
    let mut value_uids = Vec::new();
    for (key, value) in pairs {
        key_uids.push(push_object(Value::String(key.clone()), objects));
        value_uids.push(archive_config_value_into(value.clone(), objects));
    }

    let class_idx = objects.len();
    objects.push(class_descriptor(
        "NSDictionary",
        &["NSDictionary", "NSObject"],
    ));

    let mut object = Dictionary::new();
    object.insert("$class".to_string(), Value::Uid(Uid::new(class_idx as u64)));
    object.insert("NS.keys".to_string(), Value::Array(key_uids));
    object.insert("NS.objects".to_string(), Value::Array(value_uids));
    objects[object_idx] = Value::Dictionary(object);

    Value::Uid(Uid::new(object_idx as u64))
}

fn push_object(value: Value, objects: &mut Vec<Value>) -> Value {
    let index = objects.len();
    objects.push(value);
    Value::Uid(Uid::new(index as u64))
}

fn class_descriptor(class_name: &str, classes: &[&str]) -> Value {
    let mut class = Dictionary::new();
    class.insert(
        "$classname".to_string(),
        Value::String(class_name.to_string()),
    );
    class.insert(
        "$classes".to_string(),
        Value::Array(
            classes
                .iter()
                .map(|name| Value::String((*name).to_string()))
                .collect(),
        ),
    );
    Value::Dictionary(class)
}

fn build_keyed_archive(root_uid: Value, objects: Vec<Value>) -> Value {
    let mut top = Dictionary::new();
    top.insert("root".to_string(), root_uid);

    let mut doc = Dictionary::new();
    doc.insert(
        "$archiver".to_string(),
        Value::String("NSKeyedArchiver".to_string()),
    );
    doc.insert("$version".to_string(), Value::Integer(100000.into()));
    doc.insert("$top".to_string(), Value::Dictionary(top));
    doc.insert("$objects".to_string(), Value::Array(objects));
    Value::Dictionary(doc)
}

fn decode_core_profile_payload(payload: DtxPayload) -> Result<Option<CoreProfileEvent>, DtxError> {
    match payload {
        DtxPayload::Error(_) => Err(DtxError::Protocol(
            "unexpected peer error in profile payload parser".into(),
        )),
        DtxPayload::Empty => Ok(None),
        DtxPayload::Response(NSObject::Null) => Ok(None),
        DtxPayload::Response(object) => decode_core_profile_object(object),
        DtxPayload::Notification { object, .. } => decode_core_profile_object(object),
        DtxPayload::MethodInvocation { args, .. } => decode_core_profile_args(args),
        DtxPayload::Raw(bytes) => decode_core_profile_bytes(bytes),
        DtxPayload::RawWithAux { payload, aux } => {
            for arg in aux {
                if let Some(event) = decode_core_profile_object(arg)? {
                    return Ok(Some(event));
                }
            }
            if payload.is_empty() {
                Ok(None)
            } else {
                decode_core_profile_bytes(payload)
            }
        }
    }
}

fn decode_core_profile_args(args: Vec<NSObject>) -> Result<Option<CoreProfileEvent>, DtxError> {
    if let Some(bytes) = args.iter().find_map(nsobject_as_data_ref).cloned() {
        return decode_core_profile_bytes(bytes);
    }

    let object = if args.len() == 1 {
        args.into_iter().next().unwrap_or(NSObject::Null)
    } else {
        NSObject::Array(args)
    };
    decode_core_profile_object(object)
}

fn decode_core_profile_bytes(bytes: Bytes) -> Result<Option<CoreProfileEvent>, DtxError> {
    if let Some(object) = unarchive_raw_payload(&bytes) {
        decode_core_profile_object(object)
    } else {
        Ok(Some(CoreProfileEvent::RawChunk(bytes)))
    }
}

fn decode_core_profile_object(object: NSObject) -> Result<Option<CoreProfileEvent>, DtxError> {
    if let Some(bytes) = nsobject_as_data_ref(&object) {
        return decode_core_profile_bytes(bytes.clone());
    }

    if let NSObject::Dict(dict) = &object {
        if let Some(notice) = dict.get("notice").and_then(NSObject::as_str) {
            let status = dict
                .get("status")
                .and_then(nsobject_as_i64_ref)
                .unwrap_or_default();
            if status != 0 {
                return Err(DtxError::Protocol(format_core_profile_notice_error(notice)));
            }
        }
    }

    Ok(Some(CoreProfileEvent::Notice(object)))
}

fn format_core_profile_notice_error(notice: &str) -> String {
    if notice.to_ascii_lowercase().contains("could not lock kperf") {
        format!(
            "another trace, Instruments, or kperf session is already holding kperf on the device (stop it and wait a few seconds before retrying): {notice}"
        )
    } else {
        notice.to_string()
    }
}

fn nsobject_as_data_ref(value: &NSObject) -> Option<&Bytes> {
    match value {
        NSObject::Data(bytes) => Some(bytes),
        _ => None,
    }
}

fn nsobject_as_u64(value: &NSObject) -> Option<u64> {
    match value {
        NSObject::Uint(value) => Some(*value),
        NSObject::Int(value) if *value >= 0 => Some(*value as u64),
        _ => None,
    }
}

fn nsobject_as_i64_ref(value: &NSObject) -> Option<i64> {
    match value {
        NSObject::Int(value) => Some(*value),
        NSObject::Uint(value) => Some(*value as i64),
        _ => None,
    }
}

fn default_config_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn lifecycle_dtx_profile_start_distinguishes_empty_idle_from_partial_notice() {
        for partial in [false, true] {
            let (stream, mut peer) = tokio::io::duplex(4096);
            let mut session = CoreProfileSessionClient {
                conn: DtxConnection::new(stream),
                device_info_channel: 1,
                core_profile_channel: 2,
                mach_time_info: MachTimeInfo { numer: 1, denom: 1 },
                pending_event: None,
            };
            let config = CoreProfileConfig::fps_defaults();
            let caller = session.start(&config);
            let server = async {
                for _ in 0..2 {
                    read_dtx_frame(&mut peer).await.unwrap();
                }
                if partial {
                    let frame =
                        encode_dtx(91, 0, -2, false, MSG_UNKNOWN_TYPE_ONE, b"owned chunk", &[]);
                    peer.write_all(&frame[..8]).await.unwrap();
                }
                peer
            };
            let (result, mut peer) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(caller, server)
            })
            .await
            .unwrap();
            if partial {
                let error = result.unwrap_err();
                assert_eq!(crate::classify_error(&error), crate::ErrorClass::Timeout);
                assert!(
                    matches!(error, DtxError::Io(ref io) if io.get_ref().unwrap().is::<tokio::time::error::Elapsed>())
                );
                assert!(!session.conn.is_usable());
            } else {
                result.unwrap();
                assert!(session.conn.is_usable());
                peer.write_all(&encode_dtx(
                    91,
                    0,
                    -2,
                    false,
                    MSG_UNKNOWN_TYPE_ONE,
                    b"owned chunk",
                    &[],
                ))
                .await
                .unwrap();
                assert!(
                    matches!(tokio::time::timeout(Duration::from_secs(1), session.next_event()).await.unwrap().unwrap(), CoreProfileEvent::RawChunk(ref chunk) if chunk.as_ref() == b"owned chunk")
                );
                assert!(session.conn.is_usable());
            }
        }
    }

    use crate::proto::nskeyedarchiver_encode;
    use plist::Value;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::services::dtx::codec::encode_dtx;
    use crate::services::dtx::{read_dtx_frame, DtxPayload};

    const MSG_RESPONSE: u32 = 3;
    const MSG_UNKNOWN_TYPE_ONE: u32 = 1;

    #[test]
    fn resolve_stackshot_task_shared_cache_prefers_task_and_falls_back_to_stackshot() {
        let task_cache = NSObject::Dict(
            [("imageLoadAddress".to_string(), NSObject::Uint(0x180000000))]
                .into_iter()
                .collect(),
        );
        let root_cache = NSObject::Dict(
            [("imageLoadAddress".to_string(), NSObject::Uint(0x190000000))]
                .into_iter()
                .collect(),
        );

        // 1. iOS 17.1+ / iOS 27: task has its own shared_cache_dyld_load_info, no top-level entry
        let stackshot_no_root = NSObject::Dict(Default::default());
        let task_with_cache = NSObject::Dict(
            [(STACKSHOT_SHARED_CACHE_KEY.to_string(), task_cache.clone())]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            resolve_stackshot_task_shared_cache(&stackshot_no_root, &task_with_cache),
            Some(&task_cache)
        );

        // 2. Both present: task-level entry takes precedence over top-level fallback
        let stackshot_with_root = NSObject::Dict(
            [(STACKSHOT_SHARED_CACHE_KEY.to_string(), root_cache.clone())]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            resolve_stackshot_task_shared_cache(&stackshot_with_root, &task_with_cache),
            Some(&task_cache)
        );

        // 3. Task lacks entry: falls back to top-level stackshot["shared_cache_dyld_load_info"]
        let task_without_cache = NSObject::Dict(Default::default());
        assert_eq!(
            resolve_stackshot_task_shared_cache(&stackshot_with_root, &task_without_cache),
            Some(&root_cache)
        );

        // 4. Nested kcdata_stackshot fallback
        let stackshot_kcdata = NSObject::Dict(
            [("kcdata_stackshot".to_string(), stackshot_with_root.clone())]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            resolve_stackshot_task_shared_cache(&stackshot_kcdata, &task_without_cache),
            Some(&root_cache)
        );

        // 5. Neither present: returns None
        assert_eq!(
            resolve_stackshot_task_shared_cache(&stackshot_no_root, &task_without_cache),
            None
        );
    }

    #[test]
    fn time_profiler_config_sets_timer_trigger_and_optional_waiting_threads() {
        let running_only = CoreProfileConfig::time_profiler(10_000_000, false);
        assert_eq!(running_only.update_rate, 100);
        assert_eq!(running_only.kind, 1);
        assert_eq!(running_only.sample_interval_ns, Some(10_000_000));
        assert_eq!(running_only.callstack_depth, Some(128));
        assert_eq!(running_only.actions, Some(vec![vec![1, 1, 0]]));
        assert_eq!(running_only.thread_state_filter, None);

        let dict = build_config_dict(&running_only);
        assert!(dict
            .iter()
            .any(|(k, v)| k == "ur" && v.as_signed_integer() == Some(100)));
        let tc = dict
            .iter()
            .find_map(|(k, v)| if k == "tc" { v.as_array() } else { None })
            .expect("tc array");
        assert_eq!(tc.len(), 2);
        let timer = tc[0].as_dictionary().expect("timer trigger");
        assert_eq!(timer.get("tk").and_then(Value::as_signed_integer), Some(1));
        assert_eq!(
            timer.get("si").and_then(Value::as_unsigned_integer),
            Some(10_000_000)
        );
        assert_eq!(
            timer.get("csd").and_then(Value::as_signed_integer),
            Some(128)
        );
        assert!(!timer.contains_key("tsf"));
        assert!(!timer.contains_key("kdf2"));
        assert_eq!(
            timer.get("ta"),
            Some(&Value::Array(vec![Value::Array(vec![
                Value::Integer(1.into()),
                Value::Integer(1.into()),
                Value::Integer(0.into()),
            ])]))
        );

        let with_waiting = CoreProfileConfig::time_profiler(1_000_000, true);
        let archived = archive_core_profile_config(&with_waiting);
        let decoded = crate::proto::nskeyedarchiver::unarchive(&archived).expect("valid archive");
        let root = decoded.as_dict().expect("root dict");
        assert_eq!(root.get("ur").and_then(|v| v.as_int()), Some(100));
        let tc = root.get("tc").and_then(|v| v.as_array()).expect("tc array");
        assert_eq!(tc.len(), 2);
        let timer_obj = tc[0].as_dict().expect("timer trigger dict");
        assert_eq!(timer_obj.get("tk").and_then(|v| v.as_int()), Some(1));
        assert_eq!(
            timer_obj.get("si").and_then(|v| v.as_int()),
            Some(1_000_000)
        );
        assert_eq!(timer_obj.get("csd").and_then(|v| v.as_int()), Some(128));
        let tsf: Vec<i64> = timer_obj
            .get("tsf")
            .and_then(|v| v.as_array())
            .expect("tsf array")
            .iter()
            .filter_map(|v| v.as_int())
            .collect();
        assert_eq!(tsf, vec![0x10001]);
    }

    #[test]
    fn default_fps_config_matches_reference_shape() {
        let config = CoreProfileConfig::fps_defaults();
        let dict = build_config_dict(&config);
        assert!(uuid::Uuid::parse_str(&config.uuid).is_ok());

        assert!(dict.iter().any(|(key, value)| key == "rp"
            && matches!(value, Value::Integer(v) if v.as_signed() == Some(100))));
        assert!(dict
            .iter()
            .any(|(key, value)| key == "tc"
                && matches!(value, Value::Array(items) if items.len() == 1)));
        assert!(dict.iter().any(|(key, value)| key == "bm"
            && matches!(value, Value::Integer(v) if v.as_signed() == Some(0))));
        assert!(dict.iter().any(|(key, value)| key == "ur"
            && matches!(value, Value::Integer(v) if v.as_signed() == Some(500))));

        let trigger = dict
            .iter()
            .find_map(|(key, value)| match (key.as_str(), value) {
                ("tc", Value::Array(items)) => match items.first() {
                    Some(Value::Dictionary(trigger)) => Some(trigger),
                    _ => None,
                },
                _ => None,
            })
            .expect("trigger config");

        assert!(matches!(
            trigger.get("csd"),
            Some(Value::Integer(value)) if value.as_signed() == Some(128)
        ));
        assert!(matches!(
            trigger.get("kdf2"),
            Some(Value::Array(values))
                if values.len() == 1
                    && matches!(values.first(), Some(Value::Integer(value)) if value.as_unsigned() == Some(u32::MAX as u64))
        ));
        assert!(matches!(
            trigger.get("ta"),
            Some(Value::Array(values))
                if values
                    == &vec![
                        Value::Array(vec![Value::Integer(3.into())]),
                        Value::Array(vec![Value::Integer(0.into())]),
                        Value::Array(vec![Value::Integer(2.into())]),
                        Value::Array(vec![
                            Value::Integer(1.into()),
                            Value::Integer(1.into()),
                            Value::Integer(0.into()),
                        ]),
                    ]
        ));
        assert!(matches!(
            trigger.get("tk"),
            Some(Value::Integer(value)) if value.as_signed() == Some(3)
        ));
        assert_eq!(
            trigger.get("uuid"),
            Some(&Value::String(config.uuid.clone()))
        );
    }

    #[test]
    fn archived_core_profile_config_encodes_kdf2_as_nsset() {
        let data = archive_core_profile_config(&CoreProfileConfig::fps_defaults());
        let plist: Value = plist::from_bytes(&data).expect("plist");
        let objects = plist
            .as_dictionary()
            .and_then(|dict| dict.get("$objects"))
            .and_then(Value::as_array)
            .expect("$objects");

        let kdf2_classname = objects.iter().find_map(|object| {
            let dict = object.as_dictionary()?;
            let class_ref = match dict.get("$class")? {
                Value::Uid(uid) => uid.get() as usize,
                _ => return None,
            };
            let keys = dict.get("NS.keys")?.as_array()?;
            let values = dict.get("NS.objects")?.as_array()?;
            let key_index = keys.iter().position(|value| {
                matches!(value, Value::Uid(uid) if objects[uid.get() as usize].as_string() == Some("kdf2"))
            })?;
            let set_ref = match values.get(key_index)? {
                Value::Uid(uid) => uid.get() as usize,
                _ => return None,
            };
            objects
                .get(set_ref)
                .and_then(Value::as_dictionary)
                .and_then(|set_object| match set_object.get("$class")? {
                    Value::Uid(uid) => objects.get(uid.get() as usize),
                    _ => None,
                })
                .and_then(Value::as_dictionary)
                .and_then(|class| class.get("$classname"))
                .and_then(Value::as_string)
                .map(str::to_string)
                .or_else(|| {
                    objects
                        .get(class_ref)
                        .and_then(Value::as_dictionary)
                        .and_then(|class| class.get("$classname"))
                        .and_then(Value::as_string)
                        .map(str::to_string)
                })
        });

        assert_eq!(kdf2_classname.as_deref(), Some("NSSet"));
    }

    #[test]
    fn lightweight_fps_config_matches_minimal_preset_and_archives_nsset() {
        let config = CoreProfileConfig::lightweight_fps();
        assert_eq!(config.filters, vec![630_784_000, 833_617_920, 830_472_456]);
        assert_eq!(config.callstack_depth, None);
        assert_eq!(config.recording_priority, 10);
        assert_eq!(config.actions, None);
        assert_eq!(config.buffer_mode, None);
        assert_eq!(config.kind, 3);
        assert!(uuid::Uuid::parse_str(&config.uuid).is_ok());
        assert_eq!(config.uuid, config.uuid.to_uppercase());

        let dict = build_config_dict(&config);
        assert!(dict.iter().any(|(key, value)| key == "rp"
            && matches!(value, Value::Integer(v) if v.as_signed() == Some(10))));
        assert!(!dict.iter().any(|(key, _)| key == "bm"));
        assert!(dict.iter().any(|(key, value)| key == "ur"
            && matches!(value, Value::Integer(v) if v.as_signed() == Some(500))));

        let trigger = dict
            .iter()
            .find_map(|(key, value)| match (key.as_str(), value) {
                ("tc", Value::Array(items)) => match items.first() {
                    Some(Value::Dictionary(trigger)) => Some(trigger),
                    _ => None,
                },
                _ => None,
            })
            .expect("trigger config");
        assert!(!trigger.contains_key("csd"));
        assert!(!trigger.contains_key("ta"));
        assert!(matches!(
            trigger.get("tk"),
            Some(Value::Integer(value)) if value.as_signed() == Some(3)
        ));
        assert!(matches!(
            trigger.get("kdf2"),
            Some(Value::Array(values))
                if values.iter().filter_map(|v| v.as_unsigned_integer()).collect::<Vec<_>>()
                    == vec![630_784_000, 833_617_920, 830_472_456]
        ));

        // Verify archived binary plist encodes kdf2 as NSSet with all 3 filter codes
        let data = archive_core_profile_config(&config);
        let decoded = crate::proto::nskeyedarchiver::unarchive(&data).expect("valid archive");
        let root = decoded.as_dict().expect("root dict");
        assert_eq!(root.get("rp").and_then(|v| v.as_int()), Some(10));
        assert!(!root.contains_key("bm"));
        assert_eq!(root.get("ur").and_then(|v| v.as_int()), Some(500));
        let tc = root.get("tc").and_then(|v| v.as_array()).expect("tc array");
        let trigger_obj = tc[0].as_dict().expect("trigger dict");
        assert!(!trigger_obj.contains_key("csd"));
        assert!(!trigger_obj.contains_key("ta"));
        let filters: Vec<i64> = trigger_obj
            .get("kdf2")
            .and_then(|v| v.as_array())
            .expect("kdf2 set decoded to array")
            .iter()
            .filter_map(|v| v.as_int())
            .collect();
        assert_eq!(filters, vec![630_784_000, 833_617_920, 830_472_456]);
    }

    #[test]
    fn detects_notice_errors_from_archived_raw_payload() {
        let payload = nskeyedarchiver_encode::archive_dict(vec![
            (
                "notice".to_string(),
                Value::String("kperf already owned".to_string()),
            ),
            ("status".to_string(), Value::Integer(1.into())),
        ]);

        let error = decode_core_profile_payload(DtxPayload::Raw(Bytes::from(payload)))
            .expect_err("notice payload should be rejected");
        assert!(error.to_string().contains("kperf already owned"));
    }

    #[test]
    fn maps_could_not_lock_kperf_notice_to_actionable_error() {
        let payload = nskeyedarchiver_encode::archive_dict(vec![
            (
                "notice".to_string(),
                Value::String(
                    "_lockKPerf: could not lock kperf. Likely another session just started.."
                        .to_string(),
                ),
            ),
            ("status".to_string(), Value::Integer(1.into())),
        ]);

        let error = decode_core_profile_payload(DtxPayload::Raw(Bytes::from(payload)))
            .expect_err("kperf lock failure should be rejected");
        let message = error.to_string();
        assert!(message.contains("already holding kperf"));
        assert!(message.contains("could not lock kperf"));
    }

    #[test]
    fn treats_method_invocation_data_argument_as_raw_chunk() {
        let chunk = Bytes::from_static(&[1, 2, 3, 4]);

        let event = decode_core_profile_payload(DtxPayload::MethodInvocation {
            selector: String::new(),
            args: vec![NSObject::Data(chunk.clone())],
        })
        .expect("payload should decode")
        .expect("event should be emitted");

        assert_eq!(event, CoreProfileEvent::RawChunk(chunk));
    }

    #[test]
    fn accepts_core_profile_channel_and_broadcast_only() {
        assert!(is_core_profile_live_channel(2, 2));
        assert!(is_core_profile_live_channel(-1, 2));
        assert!(!is_core_profile_live_channel(1, 2));
        assert!(!is_core_profile_live_channel(99, 2));
    }

    #[tokio::test]
    async fn next_event_ignores_other_channels_and_accepts_broadcasts() {
        let (client, mut server) = tokio::io::duplex(4096);

        let task = tokio::spawn(async move {
            let mut session = CoreProfileSessionClient {
                conn: DtxConnection::new(client),
                device_info_channel: 1,
                core_profile_channel: 2,
                mach_time_info: MachTimeInfo { numer: 1, denom: 1 },
                pending_event: None,
            };
            session.next_event().await.unwrap()
        });

        let ignored_notice = nskeyedarchiver_encode::archive_string("device-info");
        server
            .write_all(&encode_dtx(
                10,
                0,
                -1,
                false,
                MSG_RESPONSE,
                &ignored_notice,
                &[],
            ))
            .await
            .unwrap();
        server
            .write_all(&encode_dtx(
                11,
                0,
                1,
                false,
                MSG_UNKNOWN_TYPE_ONE,
                b"broadcast-trace",
                &[],
            ))
            .await
            .unwrap();

        let event = task.await.unwrap();
        assert_eq!(
            event,
            CoreProfileEvent::RawChunk(Bytes::from_static(b"broadcast-trace"))
        );
    }

    #[tokio::test]
    async fn stop_waits_for_profile_end_notice_and_preserves_following_frame() {
        let (client, mut server) = tokio::io::duplex(4096);
        let mut session = CoreProfileSessionClient {
            conn: DtxConnection::new(client),
            device_info_channel: 1,
            core_profile_channel: 2,
            mach_time_info: MachTimeInfo { numer: 1, denom: 1 },
            pending_event: Some(CoreProfileEvent::Notice(NSObject::Dict(
                [("k".to_string(), NSObject::Int(5))].into_iter().collect(),
            ))),
        };
        let mut task = tokio::spawn(async move {
            session.stop_and_wait_for_end_notice().await.unwrap();
            session
        });
        let request = read_dtx_frame(&mut server).await.unwrap();
        assert!(
            matches!(request.payload, DtxPayload::MethodInvocation { selector, .. } if selector == "stop")
        );
        assert!(!request.expects_reply);
        let notice = |kind: i64| {
            nskeyedarchiver_encode::archive_dict(vec![(
                "k".to_string(),
                Value::Integer(kind.into()),
            )])
        };
        // A k=5 on the broadcast channel and the pre-stop pending k=5 are not
        // the end notice of this profile channel.
        server
            .write_all(&encode_dtx(20, 0, 1, false, MSG_RESPONSE, &notice(5), &[]))
            .await
            .unwrap();
        server
            .write_all(&encode_dtx(
                21,
                0,
                -2,
                false,
                MSG_UNKNOWN_TYPE_ONE,
                b"trailing raw",
                &[],
            ))
            .await
            .unwrap();
        server
            .write_all(&encode_dtx(22, 0, -2, false, MSG_RESPONSE, &notice(6), &[]))
            .await
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut task)
            .await
            .is_err());
        let final_notice = encode_dtx(23, 0, -2, false, MSG_RESPONSE, &notice(5), &[]);
        server.write_all(&final_notice[..12]).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(30), &mut task)
            .await
            .is_err());
        server.write_all(&final_notice[12..]).await.unwrap();
        server
            .write_all(&encode_dtx(
                24,
                0,
                -2,
                false,
                MSG_UNKNOWN_TYPE_ONE,
                b"next frame",
                &[],
            ))
            .await
            .unwrap();
        let mut session = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(session.next_event_step().await.unwrap(), Some(CoreProfileEvent::RawChunk(bytes)) if bytes.as_ref() == b"next frame")
        );
    }

    #[tokio::test]
    async fn stop_wait_propagates_profile_error_notice() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let mut session = CoreProfileSessionClient {
                conn: DtxConnection::new(client),
                device_info_channel: 1,
                core_profile_channel: 2,
                mach_time_info: MachTimeInfo { numer: 1, denom: 1 },
                pending_event: None,
            };
            session.stop_and_wait_for_end_notice().await
        });
        read_dtx_frame(&mut server).await.unwrap();
        let failure = nskeyedarchiver_encode::archive_dict(vec![
            ("notice".into(), Value::String("synthetic failure".into())),
            ("status".into(), Value::Integer(1.into())),
        ]);
        server
            .write_all(&encode_dtx(30, 0, -2, false, MSG_RESPONSE, &failure, &[]))
            .await
            .unwrap();
        let error = task.await.unwrap().unwrap_err();
        assert!(matches!(error, DtxError::Protocol(ref message) if message == "synthetic failure"));
    }

    #[tokio::test]
    async fn connect_start_and_stop_roundtrip() {
        let (client, mut server) = tokio::io::duplex(4096);

        let task = tokio::spawn(async move {
            let mut session = CoreProfileSessionClient::connect(client).await.unwrap();
            assert_eq!(session.mach_time_info().numer, 125);
            assert_eq!(session.mach_time_info().denom, 3);
            assert_eq!(session.device_info_channel(), 1);
            assert_eq!(session.core_profile_channel(), 2);
            session
                .start(&CoreProfileConfig::fps_defaults())
                .await
                .unwrap();
            session.stop().await.unwrap();
        });

        let req = read_dtx_frame(&mut server).await.unwrap();
        match req.payload {
            DtxPayload::MethodInvocation { selector, args } => {
                assert_eq!(selector, "_requestChannelWithCode:identifier:");
                assert!(
                    matches!(args.get(1), Some(NSObject::String(name)) if name == DEVICE_INFO_SVC)
                );
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        server
            .write_all(&encode_dtx(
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

        let req = read_dtx_frame(&mut server).await.unwrap();
        match req.payload {
            DtxPayload::MethodInvocation { selector, args } => {
                assert_eq!(selector, "_requestChannelWithCode:identifier:");
                assert!(
                    matches!(args.get(1), Some(NSObject::String(name)) if name == CORE_PROFILE_SESSION_SVC)
                );
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        server
            .write_all(&encode_dtx(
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

        let req = read_dtx_frame(&mut server).await.unwrap();
        match req.payload {
            DtxPayload::MethodInvocation { selector, .. } => assert_eq!(selector, "machTimeInfo"),
            other => panic!("unexpected payload: {other:?}"),
        }
        let mach_time_payload = nskeyedarchiver_encode::archive_array(vec![
            Value::Integer(0.into()),
            Value::Integer(125.into()),
            Value::Integer(3.into()),
        ]);
        server
            .write_all(&encode_dtx(
                req.identifier,
                1,
                1,
                false,
                MSG_RESPONSE,
                &mach_time_payload,
                &[],
            ))
            .await
            .unwrap();

        let req = read_dtx_frame(&mut server).await.unwrap();
        match req.payload {
            DtxPayload::MethodInvocation { selector, args } => {
                assert_eq!(selector, "setConfig:");
                assert!(matches!(
                    args.first(),
                    Some(NSObject::Dict(dict))
                        if dict.get("ur") == Some(&NSObject::Int(500))
                            && dict.get("rp") == Some(&NSObject::Int(100))
                            && dict.get("bm") == Some(&NSObject::Int(0))
                            && matches!(
                                dict.get("tc"),
                                Some(NSObject::Array(items))
                                    if matches!(
                                        items.first(),
                                        Some(NSObject::Dict(trigger))
                                            if trigger.get("csd") == Some(&NSObject::Int(128))
                                                && trigger.get("kdf2") == Some(&NSObject::Array(vec![NSObject::Int(u32::MAX as i64)]))
                                                && trigger.get("ta") == Some(&NSObject::Array(vec![
                                                    NSObject::Array(vec![NSObject::Int(3)]),
                                                    NSObject::Array(vec![NSObject::Int(0)]),
                                                    NSObject::Array(vec![NSObject::Int(2)]),
                                                    NSObject::Array(vec![
                                                        NSObject::Int(1),
                                                        NSObject::Int(1),
                                                        NSObject::Int(0),
                                                    ]),
                                                ]))
                                                && trigger.get("tk") == Some(&NSObject::Int(3))
                                    )
                            )
                ));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        assert!(!req.expects_reply);

        let req = read_dtx_frame(&mut server).await.unwrap();
        match req.payload {
            DtxPayload::MethodInvocation { selector, .. } => assert_eq!(selector, "start"),
            other => panic!("unexpected payload: {other:?}"),
        }
        assert!(!req.expects_reply);
        let start_notice = nskeyedarchiver_encode::archive_dict(vec![
            (
                "notice".to_string(),
                Value::String("recording started".to_string()),
            ),
            ("status".to_string(), Value::Integer(0.into())),
        ]);
        server
            .write_all(&encode_dtx(
                99,
                0,
                -2,
                false,
                MSG_UNKNOWN_TYPE_ONE,
                &start_notice,
                &[],
            ))
            .await
            .unwrap();

        let req = read_dtx_frame(&mut server).await.unwrap();
        match req.payload {
            DtxPayload::MethodInvocation { selector, .. } => assert_eq!(selector, "stop"),
            other => panic!("unexpected payload: {other:?}"),
        }
        assert!(!req.expects_reply);

        task.await.unwrap();
    }
}
