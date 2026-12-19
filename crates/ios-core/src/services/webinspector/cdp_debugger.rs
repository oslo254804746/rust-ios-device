//! Debugger and ScriptProfiler CDP <-> WebKit protocol translation state machine.
//!
//! Mirrors the debugger and CPU-profiler translation logic from upstream
//! `pymobiledevice3/services/web_protocol/cdp_target.py`:
//! - Enabling breakpoints and `debugger;` statements on `Debugger.enable`
//! - Translating `Debugger.setSkipAllPauses` to WebKit's active/debugger toggles
//! - Minting synthetic `jscontext:///<scriptId>.js` URLs for URL-less JSContext
//!   scripts and translating synthetic URL breakpoints to `Debugger.setBreakpoint`
//! - Translating `Debugger.setVariableValue` into `Debugger.evaluateOnCallFrame`
//! - Mapping `Profiler.start` / `Profiler.stop` onto `ScriptProfiler.*`
//! - Folding iOS 18 `asyncFunctionResume` call frames, stripping native/internal
//!   frames, normalizing scope types (`local`, `block`, `global`, `closure`) and
//!   `location` -> `startLocation`, filling `frame.url`, mapping pause reasons,
//!   and maintaining strict `Debugger.paused` / `Debugger.resumed` alternation.

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

/// Synthetic URL scheme assigned to URL-less JSContext scripts.
pub const FLAT_SCRIPT_URL_SCHEME: &str = "jscontext:";

const INTERNAL_SCRIPT_URL: &str = "__pymobiledevice3_internal__";
const WEBKIT_INTERNAL_SCRIPT_MARKERS: &[&str] = &["__InjectedScript", INTERNAL_SCRIPT_URL];
const JS_CONTEXT_EXECUTION_ID: i64 = 1;

/// Metadata cached from `Debugger.scriptParsed` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptInfo {
    pub script_id: String,
    pub url: String,
    pub source_url: Option<String>,
    pub is_synthetic_url: bool,
    pub hash: String,
    pub execution_context_id: i64,
}

/// Outcome of translating an outbound CDP command toward WebKit.
#[derive(Debug, Clone, PartialEq)]
pub enum DebuggerCommandAction {
    /// Forward `method`/`params` to WebKit, followed by any synthesized `followups`.
    Forward {
        method: String,
        params: Value,
        followups: Vec<(String, Value)>,
    },
    /// Answer the client locally with this CDP `result` payload.
    LocalReply(Value),
    /// Command was not consumed by this adapter; caller should pass it through.
    NotHandled(Value),
}

/// Stateful CDP debugger translator for either a page target or a JSContext.
#[derive(Debug, Default)]
pub struct DebuggerAdapter {
    pub enabled: bool,
    pub breakpoints_active: bool,
    pub scripts_by_id: HashMap<String, ScriptInfo>,
    pub is_paused: bool,
    pub is_jscontext: bool,
    pub last_call_frames: Vec<Value>,
    internal_script_ids: HashSet<String>,
    synthetic_url_to_script_id: HashMap<String, String>,
    pending_url_breakpoints: HashMap<String, Value>,
    bound_url_breakpoints: HashMap<String, Vec<String>>,
    default_execution_context_id: i64,
}

impl DebuggerAdapter {
    /// Construct a new adapter. Pass `is_jscontext = true` for `WirType::JavaScript`.
    pub fn new(is_jscontext: bool) -> Self {
        Self {
            is_jscontext,
            ..Self::default()
        }
    }

    /// Set the default execution context ID used when `Debugger.scriptParsed` omits it.
    pub fn set_default_execution_context_id(&mut self, id: i64) {
        self.default_execution_context_id = id;
    }

    /// Translate an outbound CDP command from the client toward WebKit.
    pub fn translate_command(&mut self, method: &str, mut params: Value) -> DebuggerCommandAction {
        match method {
            "Debugger.enable" => {
                self.enabled = true;
                self.breakpoints_active = true;
                DebuggerCommandAction::Forward {
                    method: "Debugger.enable".to_string(),
                    params,
                    followups: vec![
                        (
                            "Debugger.setBreakpointsActive".to_string(),
                            json!({ "active": true }),
                        ),
                        (
                            "Debugger.setPauseOnDebuggerStatements".to_string(),
                            json!({ "enabled": true }),
                        ),
                    ],
                }
            }
            "Debugger.disable" => {
                self.enabled = false;
                DebuggerCommandAction::Forward {
                    method: "Debugger.disable".to_string(),
                    params,
                    followups: Vec::new(),
                }
            }
            "Debugger.setBreakpointsActive" => {
                let active = params
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.breakpoints_active = active;
                DebuggerCommandAction::Forward {
                    method: "Debugger.setBreakpointsActive".to_string(),
                    params,
                    followups: vec![(
                        "Debugger.setPauseOnDebuggerStatements".to_string(),
                        json!({ "enabled": active }),
                    )],
                }
            }
            "Debugger.setSkipAllPauses" => {
                let skip = params.get("skip").and_then(Value::as_bool).unwrap_or(false);
                self.breakpoints_active = !skip;
                DebuggerCommandAction::Forward {
                    method: "Debugger.setBreakpointsActive".to_string(),
                    params: json!({ "active": !skip }),
                    followups: vec![(
                        "Debugger.setPauseOnDebuggerStatements".to_string(),
                        json!({ "enabled": !skip }),
                    )],
                }
            }
            "Debugger.setAsyncCallStackDepth" => DebuggerCommandAction::LocalReply(json!({})),
            "Debugger.setBreakpointByUrl" => self.translate_set_breakpoint_by_url(params),
            "Debugger.removeBreakpoint" => self.translate_remove_breakpoint(params),
            "Debugger.setVariableValue" => self.translate_set_variable_value(params),
            "Profiler.enable" | "Profiler.disable" | "Profiler.setSamplingInterval" => {
                DebuggerCommandAction::LocalReply(json!({}))
            }
            "Profiler.start" => DebuggerCommandAction::Forward {
                method: "ScriptProfiler.startTracking".to_string(),
                params: json!({ "includeSamples": true }),
                followups: Vec::new(),
            },
            "Profiler.stop" => DebuggerCommandAction::Forward {
                method: "ScriptProfiler.stopTracking".to_string(),
                params: json!({}),
                followups: Vec::new(),
            },
            _ => {
                // Keep `mut` uniform for future in-place command translations.
                let _ = &mut params;
                DebuggerCommandAction::NotHandled(params)
            }
        }
    }

    /// Convert a WebKit `Debugger.evaluateOnCallFrame` reply produced for
    /// `Debugger.setVariableValue` into Chrome's empty `{}` reply or an error object.
    pub fn translate_set_variable_value_reply(reply: &Value) -> Result<Value, Value> {
        let Some(result) = reply.get("result") else {
            return Err(json!({
                "code": -32000,
                "message": "could not assign variable value",
            }));
        };
        if result.get("wasThrown").and_then(Value::as_bool) == Some(true) {
            return Err(json!({
                "code": -32000,
                "message": "assignment threw an exception",
            }));
        }
        Ok(json!({}))
    }

    /// Record the device breakpoint ID created for a deferred synthetic URL breakpoint.
    pub fn record_bound_url_breakpoint(
        &mut self,
        client_breakpoint_id: &str,
        device_breakpoint_id: String,
    ) {
        self.bound_url_breakpoints
            .entry(client_breakpoint_id.to_string())
            .or_default()
            .push(device_breakpoint_id);
    }

    /// Take pending synthetic URL breakpoints that match a newly parsed JSContext script.
    pub fn take_pending_url_breakpoints_for_script(
        &mut self,
        script_id: &str,
    ) -> Vec<(String, Value)> {
        let mut matched = Vec::new();
        let keys: Vec<String> = self.pending_url_breakpoints.keys().cloned().collect();
        for key in keys {
            let matches = self
                .pending_url_breakpoints
                .get(&key)
                .and_then(|params| self.flat_breakpoint_script(params))
                .as_deref()
                == Some(script_id);
            if matches {
                if let Some(params) = self.pending_url_breakpoints.remove(&key) {
                    let mut location = json!({
                        "scriptId": script_id,
                        "lineNumber": params.get("lineNumber").and_then(Value::as_i64).unwrap_or(0),
                    });
                    if let Some(col) = params.get("columnNumber") {
                        location["columnNumber"] = col.clone();
                    }
                    let mut set_params = json!({ "location": location });
                    if let Some(condition) = params
                        .get("condition")
                        .and_then(Value::as_str)
                        .filter(|c| !c.is_empty())
                    {
                        set_params["options"] = json!({ "condition": condition });
                    }
                    matched.push((key, set_params));
                }
            }
        }
        matched
    }

    /// Translate an inbound WebKit event into zero or more Chrome CDP events.
    pub fn translate_event(&mut self, method: &str, params: Value) -> Vec<(String, Value)> {
        match method {
            "Debugger.scriptParsed" => self.translate_script_parsed(params),
            "Debugger.paused" => self.translate_paused(params),
            "Debugger.resumed" => self.translate_resumed(params),
            "Debugger.globalObjectCleared" => {
                self.is_paused = false;
                self.last_call_frames.clear();
                self.scripts_by_id.clear();
                self.synthetic_url_to_script_id.clear();
                self.internal_script_ids.clear();
                vec![
                    ("Runtime.executionContextsCleared".to_string(), json!({})),
                    ("DOM.documentUpdated".to_string(), json!({})),
                ]
            }
            _ => vec![(method.to_string(), params)],
        }
    }

    /// Return `true` when `params` targets a script that carries its own real URL
    /// rather than one of this adapter's synthetic `jscontext:` URLs.
    pub fn names_a_script_with_its_own_url(&self, params: &Value) -> bool {
        if let Some(url) = params
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        {
            return !url.starts_with(FLAT_SCRIPT_URL_SCHEME);
        }
        let Some(url_regex) = params
            .get("urlRegex")
            .and_then(Value::as_str)
            .filter(|pattern| !pattern.is_empty())
        else {
            return false;
        };
        let Ok(re) = Regex::new(url_regex) else {
            return false;
        };
        self.scripts_by_id
            .values()
            .any(|info| !info.is_synthetic_url && !info.url.is_empty() && re.is_match(&info.url))
    }

    fn translate_set_breakpoint_by_url(&mut self, mut params: Value) -> DebuggerCommandAction {
        if self.is_jscontext && !self.names_a_script_with_its_own_url(&params) {
            if let Some(script_id) = self.flat_breakpoint_script(&params) {
                let mut location = json!({
                    "scriptId": script_id,
                    "lineNumber": params.get("lineNumber").and_then(Value::as_i64).unwrap_or(0),
                });
                if let Some(col) = params.get("columnNumber") {
                    location["columnNumber"] = col.clone();
                }
                let mut set_params = json!({ "location": location });
                if let Some(condition) = params
                    .get("condition")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty())
                {
                    set_params["options"] = json!({ "condition": condition });
                }
                return DebuggerCommandAction::Forward {
                    method: "Debugger.setBreakpoint".to_string(),
                    params: set_params,
                    followups: Vec::new(),
                };
            }
            let target = params
                .get("url")
                .or_else(|| params.get("urlRegex"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let line = params
                .get("lineNumber")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let col = params
                .get("columnNumber")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let breakpoint_id = format!("{target}:{line}:{col}");
            self.pending_url_breakpoints
                .insert(breakpoint_id.clone(), params);
            return DebuggerCommandAction::LocalReply(json!({
                "breakpointId": breakpoint_id,
                "locations": [],
            }));
        }

        if let Some(obj) = params.as_object_mut() {
            if let Some(condition) = obj.remove("condition") {
                if let Some(cond_str) = condition.as_str().filter(|s| !s.is_empty()) {
                    let options = obj.entry("options").or_insert_with(|| json!({}));
                    if let Some(options_obj) = options.as_object_mut() {
                        options_obj.insert("condition".to_string(), json!(cond_str));
                    }
                }
            }
        }
        DebuggerCommandAction::Forward {
            method: "Debugger.setBreakpointByUrl".to_string(),
            params,
            followups: Vec::new(),
        }
    }

    fn translate_remove_breakpoint(&mut self, params: Value) -> DebuggerCommandAction {
        let Some(breakpoint_id) = params.get("breakpointId").and_then(Value::as_str) else {
            return DebuggerCommandAction::Forward {
                method: "Debugger.removeBreakpoint".to_string(),
                params,
                followups: Vec::new(),
            };
        };
        let had_pending = self.pending_url_breakpoints.remove(breakpoint_id).is_some();
        let bound = self
            .bound_url_breakpoints
            .remove(breakpoint_id)
            .unwrap_or_default();
        if !had_pending && bound.is_empty() {
            return DebuggerCommandAction::Forward {
                method: "Debugger.removeBreakpoint".to_string(),
                params,
                followups: Vec::new(),
            };
        }
        let mut iter = bound.into_iter();
        let Some(first) = iter.next() else {
            return DebuggerCommandAction::LocalReply(json!({}));
        };
        let followups = iter
            .map(|id| {
                (
                    "Debugger.removeBreakpoint".to_string(),
                    json!({ "breakpointId": id }),
                )
            })
            .collect();
        DebuggerCommandAction::Forward {
            method: "Debugger.removeBreakpoint".to_string(),
            params: json!({ "breakpointId": first }),
            followups,
        }
    }

    fn translate_set_variable_value(&self, params: Value) -> DebuggerCommandAction {
        let name = params
            .get("variableName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(new_value) = params.get("newValue").and_then(Value::as_object) else {
            return DebuggerCommandAction::NotHandled(params);
        };
        if !is_valid_js_identifier(name) || new_value.contains_key("objectId") {
            return DebuggerCommandAction::NotHandled(params);
        }
        let literal = if let Some(unserializable) =
            new_value.get("unserializableValue").and_then(Value::as_str)
        {
            if !is_safe_unserializable_literal(unserializable) {
                return DebuggerCommandAction::NotHandled(params);
            }
            unserializable.to_string()
        } else if let Some(value) = new_value.get("value") {
            match serde_json::to_string(value) {
                Ok(encoded) => encoded,
                Err(_) => return DebuggerCommandAction::NotHandled(params),
            }
        } else if new_value.get("type").and_then(Value::as_str) == Some("undefined") {
            "undefined".to_string()
        } else {
            "null".to_string()
        };
        let Some(call_frame_id) = params.get("callFrameId").cloned() else {
            return DebuggerCommandAction::NotHandled(params);
        };
        DebuggerCommandAction::Forward {
            method: "Debugger.evaluateOnCallFrame".to_string(),
            params: json!({
                "callFrameId": call_frame_id,
                "expression": format!("{name} = {literal}\n//# sourceURL={INTERNAL_SCRIPT_URL}"),
            }),
            followups: Vec::new(),
        }
    }

    fn flat_breakpoint_script(&self, params: &Value) -> Option<String> {
        if let Some(url) = params
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        {
            if let Some(id) = self.synthetic_url_to_script_id.get(url) {
                return Some(id.clone());
            }
        }
        let url_regex = params
            .get("urlRegex")
            .and_then(Value::as_str)
            .filter(|pattern| !pattern.is_empty())?;
        let re = Regex::new(url_regex).ok()?;
        self.synthetic_url_to_script_id
            .iter()
            .filter(|(known_url, _)| re.is_match(known_url))
            .map(|(_, id)| id.clone())
            .min()
    }

    fn translate_script_parsed(&mut self, mut params: Value) -> Vec<(String, Value)> {
        let source_url = params
            .get("sourceURL")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let existing_url = params
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let effective = if !source_url.is_empty() {
            source_url.as_str()
        } else {
            existing_url.as_str()
        };
        let script_id = params.get("scriptId").and_then(value_as_id_string);

        if WEBKIT_INTERNAL_SCRIPT_MARKERS
            .iter()
            .any(|marker| effective.contains(marker))
        {
            if let Some(id) = script_id {
                self.internal_script_ids.insert(id);
            }
            return Vec::new();
        }

        let mut final_url = existing_url.clone();
        let mut is_synthetic_url = false;
        if let Some(obj) = params.as_object_mut() {
            if !source_url.is_empty() && existing_url != source_url {
                final_url = source_url.clone();
                obj.insert("url".to_string(), json!(source_url));
                obj.insert("hasSourceURL".to_string(), json!(true));
            }
            if final_url.is_empty() && self.is_jscontext {
                if let Some(id) = script_id.as_deref() {
                    final_url = format!("{FLAT_SCRIPT_URL_SCHEME}///{id}.js");
                    is_synthetic_url = true;
                    obj.insert("url".to_string(), json!(final_url));
                    self.synthetic_url_to_script_id
                        .insert(final_url.clone(), id.to_string());
                }
            }
            if !obj.contains_key("hash") {
                let mut hasher = Sha256::new();
                hasher.update(format!(
                    "{}:{final_url}",
                    script_id.as_deref().unwrap_or("")
                ));
                let digest = hex::encode(hasher.finalize());
                obj.insert("hash".to_string(), json!(digest));
            }
            if !obj.contains_key("executionContextId") {
                let ctx_id = if self.default_execution_context_id != 0 {
                    self.default_execution_context_id
                } else {
                    JS_CONTEXT_EXECUTION_ID
                };
                obj.insert("executionContextId".to_string(), json!(ctx_id));
            }
        }

        let hash = params
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let execution_context_id = params
            .get("executionContextId")
            .and_then(Value::as_i64)
            .unwrap_or(JS_CONTEXT_EXECUTION_ID);
        if let Some(id) = script_id {
            self.scripts_by_id.insert(
                id.clone(),
                ScriptInfo {
                    script_id: id,
                    url: final_url,
                    source_url: (!source_url.is_empty()).then_some(source_url),
                    is_synthetic_url,
                    hash,
                    execution_context_id,
                },
            );
        }
        vec![("Debugger.scriptParsed".to_string(), params)]
    }

    fn translate_paused(&mut self, mut params: Value) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        if let Some(obj) = params.as_object_mut() {
            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .map(map_paused_reason)
                .unwrap_or("other");
            obj.insert("reason".to_string(), json!(reason));

            if let Some(bp_id) = obj
                .get("data")
                .and_then(|data| data.get("breakpointId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
            {
                obj.insert("hitBreakpoints".to_string(), json!([bp_id]));
            }

            let raw_frames = obj
                .get("callFrames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let all_frames = self.fold_async_function_frames(raw_frames);
            let mut frames: Vec<Value> = all_frames
                .iter()
                .filter(|frame| is_real_call_frame(frame) && !self.is_inspector_frame(frame))
                .cloned()
                .collect();
            if frames.is_empty() {
                if let Some(top) = all_frames.first() {
                    frames.push(top.clone());
                }
            }
            for frame in &mut frames {
                self.normalize_call_frame(frame);
            }
            self.last_call_frames = frames.clone();
            obj.insert("callFrames".to_string(), Value::Array(frames));
        }
        if self.is_paused {
            events.push(("Debugger.resumed".to_string(), json!({})));
        }
        self.is_paused = true;
        events.push(("Debugger.paused".to_string(), params));
        events
    }

    fn translate_resumed(&mut self, params: Value) -> Vec<(String, Value)> {
        if self.is_paused {
            self.is_paused = false;
            self.last_call_frames.clear();
            vec![("Debugger.resumed".to_string(), params)]
        } else {
            Vec::new()
        }
    }

    fn is_inspector_frame(&self, frame: &Value) -> bool {
        let Some(script_id) = frame
            .pointer("/location/scriptId")
            .and_then(value_as_id_string)
        else {
            return false;
        };
        if self.internal_script_ids.contains(&script_id) {
            return true;
        }
        self.is_jscontext && !self.scripts_by_id.contains_key(&script_id)
    }

    fn is_async_resume_frame(&self, frame: &Value) -> bool {
        if frame.get("functionName").and_then(Value::as_str) != Some("asyncFunctionResume") {
            return false;
        }
        let script_id = frame
            .pointer("/location/scriptId")
            .and_then(value_as_id_string);
        match script_id {
            Some(id) => !self.scripts_by_id.contains_key(&id),
            None => true,
        }
    }

    /// Fold JavaScriptCore <= iOS 18 async frames (`""`, `asyncFunctionResume`,
    /// `main`) into a single named frame carrying the enclosing function's name.
    fn fold_async_function_frames(&self, frames: Vec<Value>) -> Vec<Value> {
        let mut folded = Vec::with_capacity(frames.len());
        let mut index = 0;
        while index < frames.len() {
            let mut frame = frames[index].clone();
            index += 1;
            if index >= frames.len() || !self.is_async_resume_frame(&frames[index]) {
                folded.push(frame);
                continue;
            }
            let current_name = frame
                .get("functionName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if current_name.is_empty() {
                if let Some(scope_name) = frame
                    .get("scopeChain")
                    .and_then(Value::as_array)
                    .and_then(|scopes| {
                        scopes
                            .iter()
                            .filter_map(|scope| scope.get("name").and_then(Value::as_str))
                            .find(|name| !name.is_empty())
                    })
                    .map(ToOwned::to_owned)
                {
                    if let Some(obj) = frame.as_object_mut() {
                        obj.insert("functionName".to_string(), json!(scope_name));
                    }
                }
            }
            let builtin_script = frames[index]
                .pointer("/location/scriptId")
                .and_then(value_as_id_string);
            if let Some(builtin_id) = builtin_script {
                while index < frames.len()
                    && frames[index]
                        .pointer("/location/scriptId")
                        .and_then(value_as_id_string)
                        .as_deref()
                        == Some(builtin_id.as_str())
                {
                    index += 1;
                }
            } else {
                index += 1;
            }
            let folded_name = frame
                .get("functionName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let folded_script = frame
                .pointer("/location/scriptId")
                .and_then(value_as_id_string);
            if index < frames.len() && !folded_name.is_empty() {
                let outer_name = frames[index]
                    .get("functionName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let outer_script = frames[index]
                    .pointer("/location/scriptId")
                    .and_then(value_as_id_string);
                if outer_name == folded_name && outer_script == folded_script {
                    index += 1;
                }
            }
            folded.push(frame);
        }
        folded
    }

    fn normalize_call_frame(&self, frame: &mut Value) {
        let Some(obj) = frame.as_object_mut() else {
            return;
        };
        let needs_url = obj
            .get("url")
            .and_then(Value::as_str)
            .map_or(true, str::is_empty);
        if needs_url {
            let url = obj
                .get("location")
                .and_then(|loc| loc.get("scriptId"))
                .and_then(value_as_id_string)
                .and_then(|id| self.scripts_by_id.get(&id))
                .map(|info| info.url.clone())
                .unwrap_or_default();
            if !url.is_empty() || !obj.contains_key("url") {
                obj.insert("url".to_string(), json!(url));
            }
        }
        let frame_name = obj
            .get("functionName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut own_scope_pending = !frame_name.is_empty();
        if let Some(scopes) = obj.get_mut("scopeChain").and_then(Value::as_array_mut) {
            for scope in scopes {
                let Some(scope_obj) = scope.as_object_mut() else {
                    continue;
                };
                let raw_type = scope_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("closure")
                    .to_string();
                let scope_name = scope_obj.get("name").and_then(Value::as_str).unwrap_or("");
                let own = own_scope_pending && raw_type == "closure" && scope_name == frame_name;
                own_scope_pending = own_scope_pending && raw_type != "closure";
                let mapped = if own {
                    "local"
                } else {
                    map_scope_type(&raw_type)
                };
                scope_obj.insert("type".to_string(), json!(mapped));
                if let Some(location) = scope_obj.remove("location") {
                    scope_obj.insert("startLocation".to_string(), location);
                }
            }
        }
    }
}

fn value_as_id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn is_real_call_frame(frame: &Value) -> bool {
    let Some(script_id) = frame
        .pointer("/location/scriptId")
        .and_then(value_as_id_string)
    else {
        return false;
    };
    let line_number = frame
        .pointer("/location/lineNumber")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    !script_id.is_empty() && script_id != "0" && line_number >= 0
}

fn is_valid_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

fn is_safe_unserializable_literal(value: &str) -> bool {
    if matches!(value, "NaN" | "Infinity" | "-Infinity" | "-0") {
        return true;
    }
    if let Some(digits) = value.strip_suffix('n') {
        let digits = digits.strip_prefix('-').unwrap_or(digits);
        return !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn map_paused_reason(reason: &str) -> &'static str {
    match reason {
        "XHR" => "XHR",
        "DOM" => "DOM",
        "Listener" => "EventListener",
        "exception" => "exception",
        "assert" => "assert",
        "CSPViolation" => "CSPViolation",
        _ => "other",
    }
}

fn map_scope_type(scope_type: &str) -> &'static str {
    match scope_type {
        "closure" | "functionName" => "closure",
        "global" | "globalLexicalEnvironment" => "global",
        "with" => "with",
        "catch" => "catch",
        "nestedLexical" => "block",
        "functionInParameter" => "local",
        _ => "closure",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_and_skip_all_pauses_emit_webkit_followups() {
        let mut adapter = DebuggerAdapter::new(false);
        assert_eq!(
            adapter.translate_command("Debugger.enable", json!({})),
            DebuggerCommandAction::Forward {
                method: "Debugger.enable".to_string(),
                params: json!({}),
                followups: vec![
                    (
                        "Debugger.setBreakpointsActive".to_string(),
                        json!({ "active": true }),
                    ),
                    (
                        "Debugger.setPauseOnDebuggerStatements".to_string(),
                        json!({ "enabled": true }),
                    ),
                ],
            }
        );
        assert!(adapter.enabled);
        assert!(adapter.breakpoints_active);

        assert_eq!(
            adapter.translate_command("Debugger.setSkipAllPauses", json!({ "skip": true })),
            DebuggerCommandAction::Forward {
                method: "Debugger.setBreakpointsActive".to_string(),
                params: json!({ "active": false }),
                followups: vec![(
                    "Debugger.setPauseOnDebuggerStatements".to_string(),
                    json!({ "enabled": false }),
                )],
            }
        );
        assert!(!adapter.breakpoints_active);
    }

    #[test]
    fn script_parsed_promotes_source_url_drops_internals_and_mints_jscontext_url() {
        let mut adapter = DebuggerAdapter::new(true);

        // Internal injected scripts are dropped and tracked for stack filtering.
        let dropped = adapter.translate_event(
            "Debugger.scriptParsed",
            json!({ "scriptId": "900", "url": "__InjectedScript_foo" }),
        );
        assert!(dropped.is_empty());

        // sourceURL overrides empty or differing url.
        let promoted = adapter.translate_event(
            "Debugger.scriptParsed",
            json!({ "scriptId": "10", "url": "old://x", "sourceURL": "app:///bundle.js" }),
        );
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].1["url"], "app:///bundle.js");
        assert_eq!(promoted[0].1["hasSourceURL"], true);
        assert!(promoted[0].1["hash"].as_str().is_some());
        assert_eq!(promoted[0].1["executionContextId"], 1);
        assert!(!adapter.scripts_by_id["10"].is_synthetic_url);

        // URL-less JSContext script gets synthetic jscontext:///<id>.js URL.
        let synthetic =
            adapter.translate_event("Debugger.scriptParsed", json!({ "scriptId": "42" }));
        assert_eq!(synthetic[0].1["url"], "jscontext:///42.js");
        assert!(adapter.scripts_by_id["42"].is_synthetic_url);
    }

    #[test]
    fn jscontext_breakpoints_distinguish_real_urls_from_synthetic_urls() {
        let mut adapter = DebuggerAdapter::new(true);
        adapter.translate_event(
            "Debugger.scriptParsed",
            json!({ "scriptId": "7", "url": "file:///app.js" }),
        );
        adapter.translate_event("Debugger.scriptParsed", json!({ "scriptId": "8" }));

        // Real URL binds natively on device.
        let real = adapter.translate_command(
            "Debugger.setBreakpointByUrl",
            json!({ "url": "file:///app.js", "lineNumber": 5, "condition": "x > 1" }),
        );
        assert_eq!(
            real,
            DebuggerCommandAction::Forward {
                method: "Debugger.setBreakpointByUrl".to_string(),
                params: json!({
                    "url": "file:///app.js",
                    "lineNumber": 5,
                    "options": { "condition": "x > 1" },
                }),
                followups: Vec::new(),
            }
        );

        // Synthetic URL translates to Debugger.setBreakpoint by scriptId.
        let synth = adapter.translate_command(
            "Debugger.setBreakpointByUrl",
            json!({ "url": "jscontext:///8.js", "lineNumber": 3, "columnNumber": 2 }),
        );
        assert_eq!(
            synth,
            DebuggerCommandAction::Forward {
                method: "Debugger.setBreakpoint".to_string(),
                params: json!({
                    "location": { "scriptId": "8", "lineNumber": 3, "columnNumber": 2 },
                }),
                followups: Vec::new(),
            }
        );

        // Unseen synthetic URL is queued until its script parses.
        let pending = adapter.translate_command(
            "Debugger.setBreakpointByUrl",
            json!({ "url": "jscontext:///99.js", "lineNumber": 1 }),
        );
        assert_eq!(
            pending,
            DebuggerCommandAction::LocalReply(json!({
                "breakpointId": "jscontext:///99.js:1:0",
                "locations": [],
            }))
        );
        adapter.translate_event("Debugger.scriptParsed", json!({ "scriptId": "99" }));
        let ready = adapter.take_pending_url_breakpoints_for_script("99");
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, "jscontext:///99.js:1:0");
        assert_eq!(
            ready[0].1,
            json!({ "location": { "scriptId": "99", "lineNumber": 1 } })
        );
    }

    #[test]
    fn set_variable_value_and_profiler_commands_translate_properly() {
        let mut adapter = DebuggerAdapter::new(false);
        let action = adapter.translate_command(
            "Debugger.setVariableValue",
            json!({
                "callFrameId": "frame-1",
                "variableName": "count",
                "newValue": { "value": 42 },
            }),
        );
        match action {
            DebuggerCommandAction::Forward {
                method,
                params,
                followups,
            } => {
                assert_eq!(method, "Debugger.evaluateOnCallFrame");
                assert!(followups.is_empty());
                assert_eq!(params["callFrameId"], "frame-1");
                assert!(params["expression"]
                    .as_str()
                    .unwrap()
                    .starts_with("count = 42"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            DebuggerAdapter::translate_set_variable_value_reply(
                &json!({ "result": { "result": { "value": 42 } } })
            ),
            Ok(json!({}))
        );
        assert!(DebuggerAdapter::translate_set_variable_value_reply(
            &json!({ "result": { "wasThrown": true } })
        )
        .is_err());

        // Reject objectId and invalid identifiers.
        assert!(matches!(
            adapter.translate_command(
                "Debugger.setVariableValue",
                json!({
                    "callFrameId": "frame-1",
                    "variableName": "x",
                    "newValue": { "objectId": "obj-1" },
                }),
            ),
            DebuggerCommandAction::NotHandled(_)
        ));
        assert!(matches!(
            adapter.translate_command(
                "Debugger.setVariableValue",
                json!({
                    "callFrameId": "frame-1",
                    "variableName": "1;evil()",
                    "newValue": { "value": 1 },
                }),
            ),
            DebuggerCommandAction::NotHandled(_)
        ));

        assert_eq!(
            adapter.translate_command("Profiler.start", json!({})),
            DebuggerCommandAction::Forward {
                method: "ScriptProfiler.startTracking".to_string(),
                params: json!({ "includeSamples": true }),
                followups: Vec::new(),
            }
        );
        assert_eq!(
            adapter.translate_command("Profiler.stop", json!({})),
            DebuggerCommandAction::Forward {
                method: "ScriptProfiler.stopTracking".to_string(),
                params: json!({}),
                followups: Vec::new(),
            }
        );
    }

    #[test]
    fn paused_folds_ios18_async_frames_filters_internals_maps_scopes_and_alternates_resumed() {
        let mut adapter = DebuggerAdapter::new(false);
        adapter.translate_event(
            "Debugger.scriptParsed",
            json!({ "scriptId": "900", "url": "__InjectedScript_eval" }),
        );
        adapter.translate_event(
            "Debugger.scriptParsed",
            json!({ "scriptId": "5", "url": "https://example.test/main.js" }),
        );

        let paused_params = json!({
            "reason": "DebuggerStatement",
            "data": { "breakpointId": "bp-1" },
            "callFrames": [
                {
                    "callFrameId": "f0",
                    "functionName": "",
                    "location": { "scriptId": "5", "lineNumber": 12, "columnNumber": 4 },
                    "scopeChain": [
                        { "type": "nestedLexical", "location": { "scriptId": "5", "lineNumber": 11 } },
                        { "type": "closure", "name": "loadUser", "location": { "scriptId": "5", "lineNumber": 10 } },
                        { "type": "globalLexicalEnvironment" }
                    ]
                },
                {
                    "callFrameId": "f1",
                    "functionName": "asyncFunctionResume",
                    "location": { "scriptId": "builtin-1", "lineNumber": 3 }
                },
                {
                    "callFrameId": "f2",
                    "functionName": "loadUser",
                    "location": { "scriptId": "5", "lineNumber": 10, "columnNumber": 0 },
                    "scopeChain": []
                },
                {
                    "callFrameId": "f-injected",
                    "functionName": "_wrapCall",
                    "location": { "scriptId": "900", "lineNumber": 1 }
                },
                {
                    "callFrameId": "f-native",
                    "functionName": "",
                    "location": { "scriptId": "0", "lineNumber": -1 }
                }
            ]
        });

        let events = adapter.translate_event("Debugger.paused", paused_params);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "Debugger.paused");
        let p = &events[0].1;
        assert_eq!(p["reason"], "other");
        assert_eq!(p["hitBreakpoints"], json!(["bp-1"]));
        let frames = p["callFrames"].as_array().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["functionName"], "loadUser");
        assert_eq!(frames[0]["url"], "https://example.test/main.js");
        let scopes = frames[0]["scopeChain"].as_array().unwrap();
        assert_eq!(scopes[0]["type"], "block");
        assert_eq!(
            scopes[0]["startLocation"],
            json!({ "scriptId": "5", "lineNumber": 11 })
        );
        assert!(scopes[0].get("location").is_none());
        assert_eq!(scopes[1]["type"], "local");
        assert_eq!(
            scopes[1]["startLocation"],
            json!({ "scriptId": "5", "lineNumber": 10 })
        );
        assert_eq!(scopes[2]["type"], "global");

        // Second pause without intervening resumed prepends Debugger.resumed.
        let second = adapter.translate_event(
            "Debugger.paused",
            json!({
                "reason": "Listener",
                "callFrames": [{
                    "callFrameId": "f3",
                    "functionName": "onClick",
                    "location": { "scriptId": "5", "lineNumber": 20 }
                }]
            }),
        );
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].0, "Debugger.resumed");
        assert_eq!(second[1].0, "Debugger.paused");
        assert_eq!(second[1].1["reason"], "EventListener");

        // First resumed is forwarded; stray second resumed is suppressed.
        assert_eq!(
            adapter.translate_event("Debugger.resumed", json!({})).len(),
            1
        );
        assert!(!adapter.is_paused);
        assert!(adapter
            .translate_event("Debugger.resumed", json!({}))
            .is_empty());
    }
}
