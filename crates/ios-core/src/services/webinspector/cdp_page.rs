//! Stateful CDP translations backed by real WebInspector responses.
//! Protocol evidence: pinned pymobiledevice3 cdp_target.py getResourceTree,
//! snapshotRect, in-page navigation and Network interception adapters.
//! Realm/console evidence: pinned WebKit Runtime.json, PageRuntimeAgent.cpp,
//! InjectedScriptSource.js::_bind and ConsoleMessage.cpp::addToFrontend.
//! Input is refused: in-page DOM synthesis cannot meet trusted CDP input semantics.
use super::cdp_browser::{error, reply, unverified_page_error};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 128;
const MAX_REQUESTS: usize = 512;
const MAX_SCREENSHOT_BYTES: usize = 16 * 1024 * 1024;
const LOADER_ID_PREFIX: &str = "loader-";
const BINDING_MARKER: &str = "__pymobiledevice3_binding__";
const HISTORY_BINDING: &str = "__pymobiledevice3_navigated__";
const ISOLATED_WORLD_ID_BASE: i64 = 0x5000_0000;
const DESCRIBED_NODE_ID_BASE: u64 = 0x7000_0000;
const HISTORY_HOOK_JS: &str = "(function () { \
if (window !== window.top || history.__pymobiledevice3_navigated__) { return; } \
Object.defineProperty(history, '__pymobiledevice3_navigated__', {value: true}); \
const debug = console.debug.bind(console); \
const report = (kind) => debug('__pymobiledevice3_binding__', '__pymobiledevice3_navigated__', location.href, kind); \
for (const name of ['pushState', 'replaceState']) { \
const original = history[name]; \
history[name] = function () { const result = original.apply(this, arguments); report(name); return result; }; \
} \
addEventListener('popstate', () => report('popstate')); \
addEventListener('hashchange', () => report('hashchange')); \
})();";

#[derive(Default, Debug)]
pub struct PageCdpOutput {
    pub wire: Vec<Value>,
    pub client: Vec<Value>,
}
impl PageCdpOutput {
    fn wire(message: Value) -> Self {
        Self {
            wire: vec![message],
            client: vec![],
        }
    }
    fn client(message: Value) -> Self {
        Self {
            wire: vec![],
            client: vec![message],
        }
    }
}
#[derive(Debug)]
enum Translation {
    Pass,
    Evaluate,
    EvaluateAwait {
        return_by_value: bool,
        generate_preview: Option<bool>,
    },
    EvaluateAwaitSettle,
    GetProperties {
        accessor_properties_only: bool,
        non_indexed_properties_only: bool,
    },
    InitScript {
        identifier: String,
    },
    InitScriptRemove,
    ContextTree {
        event: Value,
        epoch: u64,
        serial: u64,
    },
    FrameTree,
    NavigateTree {
        url: String,
        frame_id: Option<String>,
    },
    Navigate {
        frame_id: String,
        #[allow(dead_code)]
        url: String,
        is_main_frame: bool,
    },
    NavigationHistory,
    Viewport,
    Screenshot,
    GetCookies,
    SetCookie {
        single: bool,
    },
    DeleteCookie,
    DeleteCookieUrl {
        name: String,
    },
    ClearCookies,
    EmulateNetworkConditions {
        params: Value,
    },
    DescribeNode {
        object_id: String,
    },
    DescribeNodeFrameTree {
        node: Value,
        object_id: String,
        name: String,
        url: String,
        index: Option<usize>,
    },
    ResolveDescribedNode,
    GetBoxModel,
    ScrollIntoView,
    FetchAdd {
        stage: String,
    },
    FetchEnable {
        stage: String,
    },
    FetchDisable,
    FetchRemove,
    FetchRollback {
        cause: Value,
    },
    PerformanceEnable,
    PerformanceStart,
    PerformanceStop,
    PerformanceDisable,
    PerformanceRollback {
        cause: Value,
    },
    FetchResume {
        request_id: String,
    },
    InputDispatch,
    DebuggerForward,
    DebuggerSetVariableValue,
    ProfilerStop,
}
#[derive(Debug)]
struct Pending {
    request: Value,
    translation: Translation,
    deadline: Instant,
    tree_revision: Option<u64>,
}
#[derive(Debug)]
pub struct PageCdpAdapter {
    next_id: i64,
    pending: HashMap<i64, Pending>,
    timeout: Duration,
    target_id: Option<String>,
    alias_main_frame_to_target: bool,
    lifecycle_events_enabled: bool,
    next_script_identifier: u64,
    download_behavior: Option<super::cdp::DownloadBehaviorPolicy>,
    frame_id: Option<String>,
    frame_contexts: HashMap<String, i64>,
    frame_origins: HashMap<String, String>,
    frame_epochs: HashMap<String, u64>,
    tree_revision: u64,
    announced_contexts: HashMap<i64, String>,
    announced_context_events: HashMap<i64, Value>,
    runtime_emitted_contexts: HashSet<i64>,
    realms: HashMap<i64, (String, u64)>,
    next_realm_serial: u64,
    seen_realm_ids: HashSet<i64>,
    reused_realm_ids: HashSet<i64>,
    next_exception_id: i64,
    next_isolated_world_id: i64,
    isolated_world_frames: HashMap<i64, String>,
    isolated_world_names: HashMap<i64, String>,
    auto_world_names: Vec<String>,
    announced_worlds: HashSet<(String, String)>,
    init_scripts: Vec<(String, String)>,
    bindings: Vec<(String, Option<String>)>,
    pending_runtime_enable: Option<u64>,
    runtime_enabled: bool,
    page_enabled: bool,
    console_enabled: bool,
    network_enabled: bool,
    fetch_enabled: bool,
    fetch_stage: Option<String>,
    fetch_rules: Vec<Value>,
    provisional_target_id: Option<String>,
    process_swapped_awaiting_main_frame: bool,
    history_index: usize,
    history_forward: usize,
    history_walking: bool,
    last_main_url: Option<String>,
    document_request_ids: HashMap<String, String>,
    document_request_device_ids: HashMap<String, String>,
    network_conditions: Option<Value>,
    next_described_node_id: u64,
    described_nodes: HashMap<u64, String>,
    request_meta: HashMap<String, Value>,
    paused: HashMap<String, &'static str>,
    performance_enabled: bool,
    memory_metrics: Option<Value>,
    console_rewrite: bool,
    debugger: super::cdp_debugger::DebuggerAdapter,
    detached: bool,
}
impl PageCdpAdapter {
    fn context_query_is_current(&self, translation: &Translation) -> bool {
        let Translation::ContextTree {
            event,
            epoch,
            serial,
        } = translation
        else {
            return true;
        };
        let context = &event["params"]["context"];
        let Some(frame) = context["frameId"].as_str() else {
            return false;
        };
        let Some(id) = context["id"].as_i64() else {
            return false;
        };
        self.frame_epochs.get(frame) == Some(epoch)
            && self
                .realms
                .get(&id)
                .is_some_and(|(owner, generation)| owner == frame && generation == serial)
    }
    fn remember_frame_origins(&mut self, tree: &Value) {
        if let Some(frame) = tree["frame"]["id"].as_str() {
            let origin = tree["frame"]["securityOrigin"].as_str().or_else(|| {
                tree["frame"]["url"]
                    .as_str()
                    .filter(|u| *u == "about:blank" || u.is_empty())
                    .map(|_| "null")
            });
            if let Some(origin) = origin {
                if self.frame_origins.len() < MAX_REQUESTS || self.frame_origins.contains_key(frame)
                {
                    self.frame_origins
                        .insert(frame.to_owned(), origin.to_owned());
                }
            }
        }
        if let Some(children) = tree.get("childFrames").and_then(Value::as_array) {
            for child in children {
                self.remember_frame_origins(child);
            }
        }
    }

    fn to_client_frame_id<'a>(&'a self, frame_id: &'a str) -> &'a str {
        if self.alias_main_frame_to_target && self.frame_id.as_deref() == Some(frame_id) {
            self.target_id.as_deref().unwrap_or(frame_id)
        } else {
            frame_id
        }
    }

    fn canonical_frame_id(&self, frame_id: &str) -> String {
        if self.alias_main_frame_to_target && self.target_id.as_deref() == Some(frame_id) {
            self.frame_id.clone().unwrap_or_else(|| frame_id.to_owned())
        } else {
            frame_id.to_owned()
        }
    }

    fn compose_bootstrap_script(&self) -> String {
        let mut parts = Vec::with_capacity(1 + self.bindings.len() + self.init_scripts.len());
        parts.push(HISTORY_HOOK_JS.to_owned());
        for (name, scope) in &self.bindings {
            if scope.is_none() {
                parts.push(binding_install_script(name, None));
            }
        }
        for (_, source) in &self.init_scripts {
            parts.push(source.clone());
        }
        parts
            .into_iter()
            .map(|part| format!("try {{\n{part}\n}} catch (error) {{ console.error(error); }}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn next_internal_wire_id(&mut self) -> Option<i64> {
        if self.next_id == i64::MIN {
            return None;
        }
        let id = self.next_id;
        self.next_id -= 1;
        Some(id)
    }

    fn push_internal_wire(&mut self, wire: &mut Vec<Value>, method: &str, params: Value) {
        if let Some(id) = self.next_internal_wire_id() {
            wire.push(json!({"id": id, "method": method, "params": params}));
        }
    }

    fn next_exception_id(&mut self) -> i64 {
        let id = self.next_exception_id;
        self.next_exception_id = self.next_exception_id.saturating_add(1);
        id
    }

    fn normalize_runtime_result(&mut self, result: &mut Value) {
        if let Some(obj) = result.get_mut("result") {
            normalize_remote_object_subtype(obj);
        }
        if result.get("wasThrown").and_then(Value::as_bool) == Some(true)
            && result.get("exceptionDetails").is_none()
        {
            let exception_id = self.next_exception_id();
            synthesize_exception_details(result, exception_id);
        }
    }

    fn to_client_ids(&self, message: &mut Value) {
        for key in ["params", "result"] {
            let Some(body) = message.get_mut(key).and_then(Value::as_object_mut) else {
                continue;
            };
            for id_key in ["requestId", "networkId"] {
                if let Some(req_id) = body.get(id_key).and_then(Value::as_str) {
                    if let Some(mapped) = self.document_request_ids.get(req_id) {
                        body.insert(id_key.to_string(), json!(mapped));
                    }
                }
            }
            if let Some(loader) = body.get("loaderId").and_then(Value::as_str) {
                let prefixed = prefix_loader_id(loader);
                if prefixed != loader {
                    body.insert("loaderId".to_string(), json!(prefixed));
                }
            }
            if let Some(frame) = body.get_mut("frame") {
                prefix_loader_ids_in_frame_node(frame);
            }
            if let Some(tree) = body.get_mut("frameTree") {
                prefix_loader_ids_in_tree(tree);
            }
        }
    }

    fn resolve_device_request_id(&self, client_request_id: &str) -> String {
        self.document_request_device_ids
            .get(client_request_id)
            .cloned()
            .unwrap_or_else(|| client_request_id.to_owned())
    }

    fn resolve_real_context_id(&self, context_id: i64) -> Option<i64> {
        if let Some(world_frame) = self.isolated_world_frames.get(&context_id) {
            return self.frame_contexts.get(world_frame).copied();
        }
        Some(context_id)
    }

    fn binding_contexts(&self, scope: Option<&str>) -> Vec<i64> {
        match scope {
            None => {
                let mut ids: Vec<i64> = self.frame_contexts.values().copied().collect();
                ids.sort_unstable();
                ids.dedup();
                ids
            }
            Some(world_name) => {
                let mut ids: Vec<i64> = self
                    .isolated_world_names
                    .iter()
                    .filter_map(|(id, name)| (name == world_name).then_some(*id))
                    .collect();
                ids.sort_unstable();
                ids
            }
        }
    }

    fn frame_of_object(&self, object_id: &str) -> Option<String> {
        let parsed: Value = serde_json::from_str(object_id).ok()?;
        let context_id = parsed.get("injectedScriptId")?.as_i64()?;
        self.frame_contexts
            .iter()
            .find_map(|(frame_id, &ctx)| (ctx == context_id).then(|| frame_id.clone()))
            .or_else(|| self.isolated_world_frames.get(&context_id).cloned())
    }

    fn mint_isolated_world(
        &mut self,
        canonical_frame: &str,
        client_frame: &str,
        world_name: &str,
    ) -> (i64, Value, Vec<Value>) {
        let ctx_id = self.next_isolated_world_id;
        self.next_isolated_world_id = self.next_isolated_world_id.saturating_add(1);
        self.isolated_world_frames
            .insert(ctx_id, canonical_frame.to_owned());
        self.isolated_world_names
            .insert(ctx_id, world_name.to_owned());
        self.announced_worlds
            .insert((canonical_frame.to_owned(), world_name.to_owned()));
        let unique_id = format!("{client_frame}.{ctx_id}");
        let event = json!({
            "method": "Runtime.executionContextCreated",
            "params": {
                "context": {
                    "id": ctx_id,
                    "origin": "",
                    "name": world_name,
                    "uniqueId": unique_id,
                    "auxData": {
                        "isDefault": false,
                        "type": "isolated",
                        "frameId": client_frame
                    }
                }
            }
        });
        let mut wire = Vec::new();
        let binding_names: Vec<String> = self
            .bindings
            .iter()
            .filter(|(_, scope)| scope.as_deref() == Some(world_name))
            .map(|(name, _)| name.clone())
            .collect();
        if !binding_names.is_empty() {
            let real_ctx = self.frame_contexts.get(canonical_frame).copied();
            for name in binding_names {
                let mut params = json!({"expression": binding_install_script(&name, Some(ctx_id))});
                if let Some(real_id) = real_ctx {
                    params["contextId"] = json!(real_id);
                }
                self.push_internal_wire(&mut wire, "Runtime.evaluate", params);
            }
        }
        (ctx_id, event, wire)
    }

    fn page_context_event(&mut self, event: Value) -> PageCdpOutput {
        let context = &event["params"]["context"];
        let (Some(frame), Some(id)) = (context["frameId"].as_str(), context["id"].as_i64()) else {
            return context_mapping_failed();
        };
        if !self
            .realms
            .get(&id)
            .is_some_and(|(owner, _)| owner == frame)
        {
            return PageCdpOutput::default();
        }
        let Some(origin) = self.frame_origins.get(frame) else {
            return context_mapping_failed();
        };
        let Some(name) = context["name"].as_str() else {
            return context_mapping_failed();
        };
        let is_default = context["type"] == "normal";
        let frame_owned = frame.to_owned();
        let origin_owned = origin.to_owned();
        let name_owned = name.to_owned();
        self.announced_contexts.insert(id, frame_owned.clone());
        let client_frame = self.to_client_frame_id(&frame_owned).to_owned();
        let unique_id = format!("{client_frame}.{id}");
        let client_event = json!({"method":"Runtime.executionContextCreated","params":{"context":{
            "id":id,"name":name_owned,"origin":origin_owned,"uniqueId":unique_id,
            "auxData":{"frameId":client_frame,"isDefault":is_default,"type":if is_default {"default"} else {"isolated"}}
        }}});
        self.announced_context_events
            .insert(id, client_event.clone());
        self.runtime_emitted_contexts.insert(id);
        let mut out = PageCdpOutput::client(client_event);
        if is_default {
            let worlds = self.auto_world_names.clone();
            for world_name in worlds {
                if !self
                    .announced_worlds
                    .contains(&(frame_owned.clone(), world_name.clone()))
                {
                    let (_, world_event, world_wire) =
                        self.mint_isolated_world(&frame_owned, &client_frame, &world_name);
                    out.client.push(world_event);
                    out.wire.extend(world_wire);
                }
            }
            let global_bindings: Vec<String> = self
                .bindings
                .iter()
                .filter(|(_, scope)| scope.is_none())
                .map(|(bname, _)| bname.clone())
                .collect();
            for bname in global_bindings {
                self.push_internal_wire(
                    &mut out.wire,
                    "Runtime.evaluate",
                    json!({
                        "expression": binding_install_script(&bname, Some(id)),
                        "contextId": id
                    }),
                );
            }
        }
        out
    }
    fn retire_frame(&mut self, frame: &str) -> Vec<Value> {
        self.frame_contexts.remove(frame);
        if let Some(epoch) = self.frame_epochs.get_mut(frame) {
            *epoch = epoch.wrapping_add(1);
        }
        self.realms.retain(|_, (owner, _)| owner != frame);
        let mut isolated_ids = self
            .isolated_world_frames
            .iter()
            .filter_map(|(id, owner)| (owner == frame).then_some(*id))
            .collect::<Vec<_>>();
        isolated_ids.sort_unstable();
        let mut destroyed = Vec::new();
        let client_frame = self.to_client_frame_id(frame).to_owned();
        for id in isolated_ids {
            self.isolated_world_frames.remove(&id);
            if let Some(world_name) = self.isolated_world_names.remove(&id) {
                self.announced_worlds
                    .remove(&(frame.to_owned(), world_name));
            }
            destroyed.push(json!({
                "method": "Runtime.executionContextDestroyed",
                "params": {
                    "executionContextId": id,
                    "executionContextUniqueId": format!("{client_frame}.{id}")
                }
            }));
        }
        let mut ids = self
            .announced_contexts
            .iter()
            .filter_map(|(id, owner)| (owner == frame).then_some(*id))
            .collect::<Vec<_>>();
        ids.sort_unstable();
        for id in &ids {
            self.announced_contexts.remove(id);
            self.announced_context_events.remove(id);
            self.runtime_emitted_contexts.remove(id);
        }
        destroyed.extend(ids.into_iter().map(|id| {
            json!({
                "method": "Runtime.executionContextDestroyed",
                "params": {
                    "executionContextId": id,
                    "executionContextUniqueId": format!("{client_frame}.{id}")
                }
            })
        }));
        destroyed
    }
    // WebKit binds remote objects to the same injectedScriptId used in the
    // native context event; primitive-only console calls synthesize to the
    // active main-frame default (`normal`) contextId when verified.
    fn console_event(&self, event: &Value) -> Option<Value> {
        super::cdp::resolve_page_console_api_called(
            event,
            self.frame_id.as_deref(),
            &self.frame_contexts,
            &self.announced_contexts,
            &self.reused_realm_ids,
        )
    }
    fn performance_changing(&self) -> bool {
        self.pending.values().any(|p| {
            matches!(
                p.translation,
                Translation::PerformanceEnable
                    | Translation::PerformanceStart
                    | Translation::PerformanceStop
                    | Translation::PerformanceDisable
                    | Translation::PerformanceRollback { .. }
            )
        })
    }
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|pending| pending.deadline).min()
    }
    pub fn new(timeout: Duration) -> Self {
        Self {
            next_id: -1,
            pending: HashMap::new(),
            timeout,
            target_id: None,
            alias_main_frame_to_target: false,
            lifecycle_events_enabled: false,
            next_script_identifier: 0,
            download_behavior: None,
            frame_id: None,
            frame_contexts: HashMap::new(),
            frame_origins: HashMap::new(),
            frame_epochs: HashMap::new(),
            tree_revision: 0,
            announced_contexts: HashMap::new(),
            announced_context_events: HashMap::new(),
            runtime_emitted_contexts: HashSet::new(),
            realms: HashMap::new(),
            next_realm_serial: 0,
            seen_realm_ids: HashSet::new(),
            reused_realm_ids: HashSet::new(),
            next_exception_id: 1,
            next_isolated_world_id: ISOLATED_WORLD_ID_BASE,
            isolated_world_frames: HashMap::new(),
            isolated_world_names: HashMap::new(),
            auto_world_names: Vec::new(),
            announced_worlds: HashSet::new(),
            init_scripts: Vec::new(),
            bindings: Vec::new(),
            pending_runtime_enable: None,
            runtime_enabled: false,
            page_enabled: false,
            console_enabled: false,
            network_enabled: false,
            fetch_enabled: false,
            fetch_stage: None,
            fetch_rules: Vec::new(),
            provisional_target_id: None,
            process_swapped_awaiting_main_frame: false,
            history_index: 0,
            history_forward: 0,
            history_walking: false,
            last_main_url: None,
            document_request_ids: HashMap::new(),
            document_request_device_ids: HashMap::new(),
            network_conditions: None,
            next_described_node_id: DESCRIBED_NODE_ID_BASE,
            described_nodes: HashMap::new(),
            request_meta: HashMap::new(),
            paused: HashMap::new(),
            performance_enabled: false,
            memory_metrics: None,
            console_rewrite: true,
            debugger: super::cdp_debugger::DebuggerAdapter::new(false),
            detached: false,
        }
    }
    pub fn with_target_id(timeout: Duration, target_id: impl Into<String>) -> Self {
        let mut adapter = Self::new(timeout);
        adapter.target_id = Some(target_id.into());
        adapter
    }
    pub fn set_console_rewrite(&mut self, enabled: bool) {
        self.console_rewrite = enabled;
    }
    pub fn download_behavior(&self) -> Option<&super::cdp::DownloadBehaviorPolicy> {
        self.download_behavior.as_ref()
    }
    fn issue(
        &mut self,
        request: Value,
        translation: Translation,
        method: &str,
        params: Value,
        deadline: Option<Instant>,
    ) -> PageCdpOutput {
        if self.pending.len() >= MAX_PENDING || self.next_id == i64::MIN {
            if request.get("id").is_none() {
                return context_mapping_failed();
            }
            return PageCdpOutput::client(error(
                &request,
                -32000,
                "CDP translation budget exceeded",
            ));
        }
        let id = self.next_id;
        self.next_id -= 1;
        self.pending.insert(
            id,
            Pending {
                request,
                translation,
                deadline: deadline.unwrap_or_else(|| Instant::now() + self.timeout),
                tree_revision: (method == "Page.getResourceTree").then_some(self.tree_revision),
            },
        );
        PageCdpOutput::wire(json!({"id":id,"method":method,"params":params}))
    }
    pub fn outgoing(&mut self, request: Value) -> PageCdpOutput {
        if self.detached {
            return PageCdpOutput::client(error(
                &request,
                -32000,
                "page protocol mapping is detached; reconnect",
            ));
        }
        let Some(method) = request
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return PageCdpOutput::client(error(&request, -32600, "CDP request missing method"));
        };
        if request.get("id").and_then(Value::as_u64).is_none()
            || request["id"]
                .as_u64()
                .is_some_and(|id| id > i64::MAX as u64)
        {
            return PageCdpOutput::client(error(
                &request,
                -32600,
                "CDP id must be a nonnegative signed-64 integer",
            ));
        }
        if self
            .pending
            .values()
            .any(|pending| pending.request["id"] == request["id"])
        {
            return PageCdpOutput::client(error(&request, -32600, "CDP id is already pending"));
        }
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return PageCdpOutput::client(error(&request, -32602, "params must be an object"));
        }
        let bypass_unverified = matches!(
            method.as_str(),
            "Page.getNavigationHistory" | "Page.navigateToHistoryEntry"
        ) || (method == "Runtime.evaluate"
            && params.get("throwOnSideEffect").and_then(Value::as_bool) == Some(true)
            && params
                .get("objectGroup")
                .and_then(Value::as_str)
                .is_some_and(|group| matches!(group, "completion" | "argumentsHint")));
        if !bypass_unverified {
            if let Some(err) = unverified_page_error(&request) {
                return PageCdpOutput::client(err);
            }
        }
        if matches!(method.as_str(), "Fetch.enable" | "Fetch.disable")
            && self.pending.values().any(|p| {
                matches!(
                    p.translation,
                    Translation::FetchAdd { .. }
                        | Translation::FetchEnable { .. }
                        | Translation::FetchDisable
                        | Translation::FetchRemove
                        | Translation::FetchRollback { .. }
                )
            })
        {
            return PageCdpOutput::client(error(&request, -32000, "Fetch state change is pending"));
        }
        match method.as_str() {
            "Runtime.evaluate" => {
                if params.get("uniqueContextId").is_some()
                    || params.get("executionContextId").is_some()
                {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "unsupported execution context selector",
                    ));
                }
                let mut eval_params = params;
                let repl_mode = eval_params
                    .as_object_mut()
                    .and_then(|obj| obj.remove("replMode"))
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                let mut rewrote_async = false;
                if repl_mode && self.console_rewrite {
                    if let Some(raw_expr) = eval_params.get("expression").and_then(Value::as_str) {
                        let expr = super::cdp_repl::rewrite_console_expression(raw_expr);
                        rewrote_async = expr.starts_with(
                            "(promise => (promise.catch(() => {}), promise))((async () => {",
                        );
                        eval_params["expression"] = json!(expr);
                    }
                }
                if eval_params
                    .get("throwOnSideEffect")
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    if let Some(obj) = eval_params.as_object_mut() {
                        obj.remove("throwOnSideEffect");
                    }
                }
                translate_user_gesture(&mut eval_params);
                if let Some(context) = eval_params.get("contextId").cloned() {
                    let Some(ctx_id) = context.as_i64() else {
                        return PageCdpOutput::client(error(
                            &request,
                            -32602,
                            "unknown or retired execution context",
                        ));
                    };
                    if let Some(world_frame) = self.isolated_world_frames.get(&ctx_id).cloned() {
                        let real_ctx = self.frame_contexts.get(&world_frame).copied();
                        if real_ctx.is_none()
                            && self.frame_id.as_deref() != Some(world_frame.as_str())
                        {
                            return PageCdpOutput::client(error(
                                &request,
                                -32000,
                                "no execution context for isolated world frame",
                            ));
                        }
                        if let Some(real_id) = real_ctx {
                            eval_params["contextId"] = json!(real_id);
                        } else if let Some(obj) = eval_params.as_object_mut() {
                            obj.remove("contextId");
                        }
                    } else if !self.announced_contexts.contains_key(&ctx_id) {
                        return PageCdpOutput::client(error(
                            &request,
                            -32602,
                            "unknown or retired execution context",
                        ));
                    }
                }
                let await_promise = rewrote_async
                    || eval_params
                        .get("awaitPromise")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                if await_promise {
                    let return_by_value = eval_params
                        .get("returnByValue")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let generate_preview =
                        eval_params.get("generatePreview").and_then(Value::as_bool);
                    if let Some(obj) = eval_params.as_object_mut() {
                        obj.remove("awaitPromise");
                        obj.remove("returnByValue");
                    }
                    self.issue(
                        request,
                        Translation::EvaluateAwait {
                            return_by_value,
                            generate_preview,
                        },
                        "Runtime.evaluate",
                        eval_params,
                        None,
                    )
                } else {
                    self.issue(
                        request,
                        Translation::Evaluate,
                        "Runtime.evaluate",
                        eval_params,
                        None,
                    )
                }
            }
            "Runtime.callFunctionOn" => {
                let mut call_params = params;
                translate_user_gesture(&mut call_params);
                self.issue(
                    request,
                    Translation::Evaluate,
                    "Runtime.callFunctionOn",
                    call_params,
                    None,
                )
            }
            "Runtime.getProperties" => {
                let Some(object_id) = params.get("objectId").and_then(Value::as_str) else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "Runtime.getProperties requires string objectId",
                    ));
                };
                let own_properties = params
                    .get("ownProperties")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let generate_preview = params
                    .get("generatePreview")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let accessor_properties_only = params
                    .get("accessorPropertiesOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let non_indexed_properties_only = params
                    .get("nonIndexedPropertiesOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.issue(
                    request,
                    Translation::GetProperties {
                        accessor_properties_only,
                        non_indexed_properties_only,
                    },
                    "Runtime.getProperties",
                    json!({
                        "objectId": object_id,
                        "ownProperties": own_properties,
                        "generatePreview": generate_preview
                    }),
                    None,
                )
            }
            "Runtime.addBinding" => {
                let Some(name) = params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "Runtime.addBinding requires a non-empty string name",
                    ));
                };
                let mut out = PageCdpOutput::client(reply(&request, json!({})));
                if let Some(ctx_id) = params.get("executionContextId").and_then(Value::as_i64) {
                    let mut eval_params =
                        json!({"expression": binding_install_script(&name, Some(ctx_id))});
                    if let Some(real_id) = self.resolve_real_context_id(ctx_id) {
                        eval_params["contextId"] = json!(real_id);
                    }
                    self.push_internal_wire(&mut out.wire, "Runtime.evaluate", eval_params);
                } else {
                    let scope = params
                        .get("executionContextName")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(existing) = self.bindings.iter_mut().find(|(n, _)| n == &name) {
                        existing.1 = scope.clone();
                    } else {
                        self.bindings.push((name.clone(), scope.clone()));
                    }
                    if scope.is_none() {
                        let source = self.compose_bootstrap_script();
                        self.push_internal_wire(
                            &mut out.wire,
                            "Page.setBootstrapScript",
                            json!({"source": source}),
                        );
                    }
                    for ctx_id in self.binding_contexts(scope.as_deref()) {
                        let mut eval_params =
                            json!({"expression": binding_install_script(&name, Some(ctx_id))});
                        if let Some(real_id) = self.resolve_real_context_id(ctx_id) {
                            eval_params["contextId"] = json!(real_id);
                        }
                        self.push_internal_wire(&mut out.wire, "Runtime.evaluate", eval_params);
                    }
                }
                out
            }
            "Runtime.removeBinding" => {
                let Some(name) = params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "Runtime.removeBinding requires a non-empty string name",
                    ));
                };
                let removed_scope = self
                    .bindings
                    .iter()
                    .position(|(n, _)| n == &name)
                    .map(|idx| self.bindings.remove(idx).1);
                let mut out = PageCdpOutput::client(reply(&request, json!({})));
                let is_global = matches!(removed_scope, Some(None));
                let scope = removed_scope.flatten();
                if is_global {
                    let source = self.compose_bootstrap_script();
                    self.push_internal_wire(
                        &mut out.wire,
                        "Page.setBootstrapScript",
                        json!({"source": source}),
                    );
                }
                let mut contexts = self.binding_contexts(scope.as_deref());
                if is_global {
                    contexts.extend(self.isolated_world_names.keys().copied());
                    contexts.sort_unstable();
                    contexts.dedup();
                }
                let delete_expr = format!(
                    "delete globalThis[{}];",
                    serde_json::to_string(&name).unwrap()
                );
                for ctx_id in contexts {
                    let mut eval_params = json!({"expression": delete_expr});
                    if let Some(real_id) = self.resolve_real_context_id(ctx_id) {
                        eval_params["contextId"] = json!(real_id);
                    }
                    self.push_internal_wire(&mut out.wire, "Runtime.evaluate", eval_params);
                }
                out
            }
            "HeapProfiler.collectGarbage" => {
                self.issue(request, Translation::Pass, "Heap.gc", json!({}), None)
            }
            "Performance.enable" => {
                if params
                    .get("timeDomain")
                    .is_some_and(|value| value != "timeTicks")
                {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "only device elapsed-time metrics are available",
                    ));
                }
                if self.performance_enabled {
                    return PageCdpOutput::client(reply(&request, json!({})));
                }
                if self.performance_changing() {
                    return PageCdpOutput::client(error(
                        &request,
                        -32000,
                        "Performance state change is pending",
                    ));
                }
                self.memory_metrics = None;
                self.issue(
                    request,
                    Translation::PerformanceEnable,
                    "Memory.enable",
                    json!({}),
                    None,
                )
            }
            "Performance.disable" => {
                if self.performance_changing() {
                    return PageCdpOutput::client(error(
                        &request,
                        -32000,
                        "Performance state change is pending",
                    ));
                }
                if !self.performance_enabled {
                    return PageCdpOutput::client(reply(&request, json!({})));
                }
                self.issue(
                    request,
                    Translation::PerformanceStop,
                    "Memory.stopTracking",
                    json!({}),
                    None,
                )
            }
            "Performance.getMetrics" => {
                if let Some(metrics) = self
                    .memory_metrics
                    .as_ref()
                    .filter(|_| self.performance_enabled)
                {
                    return PageCdpOutput::client(reply(&request, json!({"metrics":metrics})));
                }
                PageCdpOutput::client(error(
                    &request,
                    -32000,
                    "enable Performance and wait for a device memory sample",
                ))
            }
            "Runtime.enable" => {
                self.runtime_enabled = true;
                self.pending_runtime_enable = request.get("id").and_then(Value::as_u64);
                self.runtime_emitted_contexts.clear();
                PageCdpOutput::wire(request)
            }
            "Runtime.disable" => {
                self.runtime_enabled = false;
                self.runtime_emitted_contexts.clear();
                PageCdpOutput::wire(request)
            }
            "Page.enable" | "Page.disable" | "Console.enable" | "Console.disable" => {
                let is_page_enable = method == "Page.enable";
                match method.as_str() {
                    "Page.enable" => self.page_enabled = true,
                    "Page.disable" => self.page_enabled = false,
                    "Console.enable" => self.console_enabled = true,
                    "Console.disable" => self.console_enabled = false,
                    _ => {}
                }
                let mut out = self.issue(request, Translation::Pass, &method, params, None);
                if is_page_enable && !out.wire.is_empty() {
                    let source = self.compose_bootstrap_script();
                    self.push_internal_wire(
                        &mut out.wire,
                        "Page.setBootstrapScript",
                        json!({"source": source}),
                    );
                }
                out
            }
            "Network.enable" => {
                self.network_enabled = true;
                PageCdpOutput::wire(request)
            }
            "Network.disable" => {
                self.network_enabled = false;
                PageCdpOutput::wire(request)
            }
            "Page.reload" => {
                let ignore_cache = params
                    .get("ignoreCache")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.issue(
                    request,
                    Translation::Pass,
                    "Page.reload",
                    json!({"ignoreCache": ignore_cache}),
                    None,
                )
            }
            "Page.setDownloadBehavior" => {
                match super::cdp::validate_download_behavior_params(&params) {
                    Ok(policy) => {
                        self.download_behavior = Some(policy);
                        PageCdpOutput::client(reply(&request, json!({})))
                    }
                    Err(reason) => PageCdpOutput::client(error(&request, -32602, &reason)),
                }
            }
            "Input.dispatchMouseEvent"
            | "Input.dispatchKeyEvent"
            | "Input.insertText"
            | "Input.dispatchTouchEvent" => {
                match super::cdp::build_input_dispatch_expression(&method, &params) {
                    Ok(expression) => {
                        let mut eval_params = json!({
                            "expression": expression,
                            "returnByValue": true,
                        });
                        if let Some(main_frame) = self.frame_id.as_deref() {
                            if let Some(&ctx_id) = self.frame_contexts.get(main_frame) {
                                if self.announced_contexts.contains_key(&ctx_id) {
                                    eval_params["contextId"] = json!(ctx_id);
                                }
                            }
                        }
                        self.issue(
                            request,
                            Translation::InputDispatch,
                            "Runtime.evaluate",
                            eval_params,
                            None,
                        )
                    }
                    Err(reason) => PageCdpOutput::client(error(&request, -32602, &reason)),
                }
            }
            "Log.enable" => {
                self.alias_main_frame_to_target = true;
                let mut out = PageCdpOutput::client(reply(&request, json!({})));
                if !self.console_enabled {
                    self.console_enabled = true;
                    self.push_internal_wire(&mut out.wire, "Console.enable", json!({}));
                }
                out
            }
            "Log.disable" | "Log.clear" => PageCdpOutput::client(reply(&request, json!({}))),
            "Page.setLifecycleEventsEnabled" => {
                let Some(enabled) = params.get("enabled").and_then(Value::as_bool) else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "enabled must be a boolean",
                    ));
                };
                self.lifecycle_events_enabled = enabled;
                self.alias_main_frame_to_target = true;
                PageCdpOutput::client(reply(&request, json!({})))
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                let Some(source) = params
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "source must be a string",
                    ));
                };
                self.next_script_identifier = self.next_script_identifier.saturating_add(1);
                let identifier = self.next_script_identifier.to_string();
                let world_name = params
                    .get("worldName")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                if let Some(world_name) = world_name {
                    if !self.auto_world_names.iter().any(|w| w == world_name) {
                        self.auto_world_names.push(world_name.to_owned());
                    }
                    return PageCdpOutput::client(reply(
                        &request,
                        json!({"identifier": identifier}),
                    ));
                }
                let run_immediately = params
                    .get("runImmediately")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.init_scripts.push((identifier.clone(), source.clone()));
                let composed = self.compose_bootstrap_script();
                let mut out = self.issue(
                    request,
                    Translation::InitScript { identifier },
                    "Page.setBootstrapScript",
                    json!({"source": composed}),
                    None,
                );
                if run_immediately && !out.wire.is_empty() {
                    let mut eval_params = json!({"expression": source});
                    if let Some(main_frame) = self.frame_id.as_deref() {
                        if let Some(&ctx_id) = self.frame_contexts.get(main_frame) {
                            if self.announced_contexts.contains_key(&ctx_id) {
                                eval_params["contextId"] = json!(ctx_id);
                            }
                        }
                    }
                    self.push_internal_wire(&mut out.wire, "Runtime.evaluate", eval_params);
                }
                out
            }
            "Page.removeScriptToEvaluateOnNewDocument" => {
                let Some(identifier) = params.get("identifier").and_then(Value::as_str) else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "identifier must be a string",
                    ));
                };
                let before = self.init_scripts.len();
                self.init_scripts.retain(|(id, _)| id != identifier);
                if self.init_scripts.len() != before {
                    let composed = self.compose_bootstrap_script();
                    self.issue(
                        request,
                        Translation::InitScriptRemove,
                        "Page.setBootstrapScript",
                        json!({"source": composed}),
                        None,
                    )
                } else {
                    PageCdpOutput::client(reply(&request, json!({})))
                }
            }
            "Page.setFontFamilies"
            | "Page.setInterceptFileChooserDialog"
            | "Target.setAutoAttach"
            | "Runtime.runIfWaitingForDebugger"
            | "Emulation.setFocusEmulationEnabled"
            | "Emulation.setEmulatedMedia"
            | "Emulation.setDeviceMetricsOverride"
            | "Emulation.setTouchEmulationEnabled"
            | "Emulation.setUserAgentOverride"
            | "Emulation.setGeolocationOverride" => {
                PageCdpOutput::client(reply(&request, json!({})))
            }
            "Page.createIsolatedWorld" => {
                let raw_frame_id = match params.get("frameId") {
                    Some(v) => match v.as_str().filter(|s| !s.is_empty()) {
                        Some(s) => s.to_owned(),
                        None => {
                            return PageCdpOutput::client(error(
                                &request,
                                -32602,
                                "frameId must be a nonempty string",
                            ));
                        }
                    },
                    None => self
                        .frame_id
                        .clone()
                        .or_else(|| self.target_id.clone())
                        .unwrap_or_default(),
                };
                let canonical_frame = self.canonical_frame_id(&raw_frame_id);
                let client_frame = self.to_client_frame_id(&canonical_frame).to_owned();
                let world_name = params
                    .get("worldName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let (ctx_id, event, wire) =
                    self.mint_isolated_world(&canonical_frame, &client_frame, world_name);
                PageCdpOutput {
                    wire,
                    client: vec![
                        event,
                        reply(&request, json!({"executionContextId": ctx_id})),
                    ],
                }
            }
            "Page.getNavigationHistory" => {
                let mut eval_params = json!({
                    "expression": "(() => { const entries = window.navigation && navigation.currentEntry ? navigation.entries() : []; return { length: history.length, urls: entries.map(entry => entry.url || ''), index: entries.length ? navigation.currentEntry.index : 0, href: window.location.href || '', title: document.title || '' }; })()",
                    "returnByValue": true
                });
                if let Some(main_frame) = self.frame_id.as_deref() {
                    if let Some(&ctx_id) = self.frame_contexts.get(main_frame) {
                        if self.announced_contexts.contains_key(&ctx_id) {
                            eval_params["contextId"] = json!(ctx_id);
                        }
                    }
                }
                self.issue(
                    request,
                    Translation::NavigationHistory,
                    "Runtime.evaluate",
                    eval_params,
                    None,
                )
            }
            "Page.navigateToHistoryEntry" => {
                let Some(entry_id) = params.get("entryId").and_then(Value::as_i64) else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "entryId must be an integer",
                    ));
                };
                let delta = entry_id.saturating_sub(self.history_index as i64);
                self.history_forward = (self.history_forward as i64 - delta).max(0) as usize;
                self.history_walking = true;
                let mut eval_params = json!({"expression": format!("history.go({delta})")});
                if let Some(main_frame) = self.frame_id.as_deref() {
                    if let Some(&ctx_id) = self.frame_contexts.get(main_frame) {
                        if self.announced_contexts.contains_key(&ctx_id) {
                            eval_params["contextId"] = json!(ctx_id);
                        }
                    }
                }
                let mut out = PageCdpOutput::client(reply(&request, json!({})));
                self.push_internal_wire(&mut out.wire, "Runtime.evaluate", eval_params);
                out
            }
            "Page.getFrameTree" | "Page.getResourceTree" => self.issue(
                request,
                Translation::FrameTree,
                "Page.getResourceTree",
                params,
                None,
            ),
            "Page.navigate" => {
                let Some(url) = params
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty() && url.len() <= 16 * 1024)
                else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "navigate requires a bounded URL",
                    ));
                };
                if params
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|key| !["url", "frameId"].contains(&key.as_str()))
                {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "navigation options lack a verified mapping",
                    ));
                }
                if self.pending.values().any(|pending| {
                    matches!(
                        pending.translation,
                        Translation::Navigate { .. } | Translation::NavigateTree { .. }
                    )
                }) {
                    return PageCdpOutput::client(error(
                        &request,
                        -32000,
                        "a navigation is already pending",
                    ));
                }
                if params
                    .get("frameId")
                    .is_some_and(|id| id.as_str().map_or(true, |id| id.is_empty()))
                {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "frameId must be a nonempty string",
                    ));
                }
                let target_frame_id = params.get("frameId").and_then(Value::as_str).map(|fid| {
                    if self.alias_main_frame_to_target && self.target_id.as_deref() == Some(fid) {
                        self.frame_id.clone().unwrap_or_else(|| fid.to_owned())
                    } else {
                        fid.to_owned()
                    }
                });
                let url = url.to_owned();
                let mut output = self.issue(
                    request,
                    Translation::NavigateTree {
                        url,
                        frame_id: target_frame_id,
                    },
                    "Page.getResourceTree",
                    json!({}),
                    None,
                );
                if !self.page_enabled && !output.wire.is_empty() && self.next_id != i64::MIN {
                    self.page_enabled = true;
                    let id = self.next_id;
                    self.next_id -= 1;
                    output
                        .wire
                        .push(json!({"id": id, "method": "Page.enable", "params": {}}));
                }
                output
            }
            "Page.captureScreenshot" => {
                if params
                    .get("format")
                    .and_then(Value::as_str)
                    .is_some_and(|format| format != "png")
                    || params.as_object().unwrap().keys().any(|key| {
                        !["format", "clip", "captureBeyondViewport", "fromSurface"]
                            .contains(&key.as_str())
                    })
                    || params.get("captureBeyondViewport").and_then(Value::as_bool) == Some(true)
                    || params.get("fromSurface").and_then(Value::as_bool) == Some(false)
                {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "only PNG viewport/scale-1 clip screenshots are supported",
                    ));
                }
                if let Some(clip) = params.get("clip") {
                    let Some(rect) = screenshot_rect(clip) else {
                        return PageCdpOutput::client(error(
                            &request,
                            -32602,
                            "invalid screenshot rectangle or scale",
                        ));
                    };
                    self.issue(
                        request,
                        Translation::Screenshot,
                        "Page.snapshotRect",
                        rect,
                        None,
                    )
                } else {
                    self.issue(request,Translation::Viewport,"Runtime.evaluate",json!({"expression":"({x:window.scrollX,y:window.scrollY,width:window.innerWidth,height:window.innerHeight})","returnByValue":true}),None)
                }
            }
            "Fetch.enable" => {
                if self.fetch_enabled || !self.paused.is_empty() {
                    return PageCdpOutput::client(error(
                        &request,
                        -32000,
                        "Fetch already enabled or paused requests remain",
                    ));
                }
                let patterns = params.get("patterns").and_then(Value::as_array);
                if params.get("handleAuthRequests").and_then(Value::as_bool) == Some(true)
                    || params
                        .as_object()
                        .unwrap()
                        .keys()
                        .any(|key| !["patterns", "handleAuthRequests"].contains(&key.as_str()))
                    || patterns.is_some_and(|patterns| {
                        patterns.len() != 1
                            || patterns[0].as_object().map_or(true, |p| {
                                p.keys().any(|key| {
                                    !["urlPattern", "requestStage"].contains(&key.as_str())
                                })
                            })
                    })
                {
                    return PageCdpOutput::client(error(&request,-32602,"only one wildcard interception pattern without auth/resource filter is supported"));
                }
                let pattern = patterns
                    .and_then(|p| p.first())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if pattern
                    .get("urlPattern")
                    .and_then(Value::as_str)
                    .is_some_and(|pattern| pattern != "*")
                {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "only wildcard URL interception is supported",
                    ));
                }
                let stage = match pattern
                    .get("requestStage")
                    .and_then(Value::as_str)
                    .unwrap_or("Request")
                {
                    "Request" => "request",
                    "Response" => "response",
                    _ => {
                        return PageCdpOutput::client(error(
                            &request,
                            -32602,
                            "invalid interception stage",
                        ))
                    }
                };
                let mut output = self.issue(
                    request,
                    Translation::FetchAdd {
                        stage: stage.to_owned(),
                    },
                    "Network.addInterception",
                    json!({"url":".*","stage":stage,"isRegex":true}),
                    None,
                );
                if !self.network_enabled && !output.wire.is_empty() && self.next_id != i64::MIN {
                    self.network_enabled = true;
                    let id = self.next_id;
                    self.next_id -= 1;
                    output
                        .wire
                        .push(json!({"id": id, "method": "Network.enable", "params": {}}));
                }
                output
            }
            "Fetch.disable" => {
                if !self.fetch_enabled {
                    return PageCdpOutput::client(reply(&request, json!({})));
                }
                self.issue(
                    request,
                    Translation::FetchDisable,
                    "Network.setInterceptionEnabled",
                    json!({"enabled":false}),
                    None,
                )
            }
            "Network.getCookies" | "Network.getAllCookies" | "Storage.getCookies" => self.issue(
                request,
                Translation::GetCookies,
                "Page.getCookies",
                json!({}),
                None,
            ),
            "Network.setCookie" | "Network.setCookies" | "Storage.setCookies" => {
                let single = method == "Network.setCookie";
                let cookies = if single {
                    if params.get("name").and_then(Value::as_str).is_none() {
                        return PageCdpOutput::client(error(
                            &request,
                            -32602,
                            "Network.setCookie requires string name",
                        ));
                    }
                    vec![params]
                } else {
                    match params.get("cookies").and_then(Value::as_array) {
                        Some(list) => list.clone(),
                        None => {
                            return PageCdpOutput::client(error(
                                &request,
                                -32602,
                                "cookies must be an array",
                            ));
                        }
                    }
                };
                if cookies.is_empty() {
                    return PageCdpOutput::client(reply(&request, json!({})));
                }
                let converted: Vec<Value> = cookies.iter().map(cdp_cookie_to_webkit).collect();
                let mut wire = Vec::with_capacity(converted.len());
                for cookie in &converted[..converted.len() - 1] {
                    self.push_internal_wire(&mut wire, "Page.setCookie", json!({"cookie": cookie}));
                }
                let mut out = self.issue(
                    request,
                    Translation::SetCookie { single },
                    "Page.setCookie",
                    json!({"cookie": converted[converted.len() - 1]}),
                    None,
                );
                wire.extend(out.wire);
                out.wire = wire;
                out
            }
            "Network.deleteCookies" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let resolved_url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        params
                            .get("domain")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|domain| {
                                let path = params
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("/");
                                format!("https://{}{}", domain.trim_start_matches('.'), path)
                            })
                    });
                if let Some(url) = resolved_url {
                    self.issue(
                        request,
                        Translation::DeleteCookie,
                        "Page.deleteCookie",
                        json!({"cookieName": name, "url": url}),
                        None,
                    )
                } else {
                    self.issue(
                        request,
                        Translation::DeleteCookieUrl { name },
                        "Runtime.evaluate",
                        json!({"expression": "location.href", "returnByValue": true}),
                        None,
                    )
                }
            }
            "Network.clearBrowserCookies" | "Storage.clearCookies" => self.issue(
                request,
                Translation::ClearCookies,
                "Page.getCookies",
                json!({}),
                None,
            ),
            "Network.emulateNetworkConditions" => {
                if params.get("offline").and_then(Value::as_bool) == Some(true) {
                    return PageCdpOutput::client(error(
                        &request,
                        -32000,
                        "WebKit cannot emulate an offline network",
                    ));
                }
                let webkit_params = webkit_network_conditions(&params);
                if webkit_params.as_object().is_some_and(|o| o.is_empty())
                    && self.network_conditions.is_none()
                {
                    return PageCdpOutput::client(reply(&request, json!({})));
                }
                self.issue(
                    request,
                    Translation::EmulateNetworkConditions {
                        params: webkit_params.clone(),
                    },
                    "Network.setEmulatedConditions",
                    webkit_params,
                    None,
                )
            }
            "Network.getResponseBody" | "Network.getRequestPostData" => {
                let mut req = request;
                if let Some(client_id) = req
                    .get("params")
                    .and_then(|p| p.get("requestId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let device_id = self.resolve_device_request_id(&client_id);
                    if device_id != client_id {
                        req["params"]["requestId"] = json!(device_id);
                    }
                }
                PageCdpOutput::wire(req)
            }
            "DOM.describeNode" => {
                let Some(object_id) = params
                    .get("objectId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    return PageCdpOutput::wire(request);
                };
                self.issue(
                    request,
                    Translation::DescribeNode {
                        object_id: object_id.clone(),
                    },
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "returnByValue": true,
                        "functionDeclaration": "function() { if (!this.nodeType) { return null; } if (!this.tagName) { return { nodeName: this.nodeName, localName: '', nodeType: this.nodeType }; } const tag = this.tagName.toLowerCase(); const frames = Array.prototype.slice.call(this.ownerDocument.querySelectorAll('iframe, frame')); return { nodeName: this.tagName, localName: tag, nodeType: 1, isFrame: tag === 'iframe' || tag === 'frame', index: frames.indexOf(this), name: this.getAttribute ? (this.getAttribute('name') || '') : '', url: this.src || '' }; }"
                    }),
                    None,
                )
            }
            "DOM.resolveNode" => {
                if let Some(backend_id) = params.get("backendNodeId").and_then(Value::as_u64) {
                    if let Some(object_id) = self.described_nodes.get(&backend_id).cloned() {
                        return self.issue(
                            request,
                            Translation::ResolveDescribedNode,
                            "Runtime.callFunctionOn",
                            json!({
                                "objectId": object_id,
                                "functionDeclaration": "function() { return this; }"
                            }),
                            None,
                        );
                    }
                }
                PageCdpOutput::wire(request)
            }
            "DOM.getBoxModel" => {
                let Some(object_id) = params.get("objectId").and_then(Value::as_str) else {
                    return PageCdpOutput::wire(request);
                };
                self.issue(
                    request,
                    Translation::GetBoxModel,
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "returnByValue": true,
                        "functionDeclaration": "function() { const node = this.nodeType === Node.ELEMENT_NODE ? this : this.parentElement; if (!node || !node.isConnected) { return null; } const rect = node.getBoundingClientRect(); const style = window.getComputedStyle(node); const px = name => parseFloat(style.getPropertyValue(name)) || 0; return { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom, width: node.offsetWidth || rect.width, height: node.offsetHeight || rect.height, mt: px('margin-top'), mr: px('margin-right'), mb: px('margin-bottom'), ml: px('margin-left'), bt: px('border-top-width'), br: px('border-right-width'), bb: px('border-bottom-width'), bl: px('border-left-width'), pt: px('padding-top'), pr: px('padding-right'), pb: px('padding-bottom'), pl: px('padding-left') }; }"
                    }),
                    None,
                )
            }
            "DOM.scrollIntoViewIfNeeded" => {
                let Some(object_id) = params.get("objectId").and_then(Value::as_str) else {
                    return PageCdpOutput::wire(request);
                };
                self.issue(
                    request,
                    Translation::ScrollIntoView,
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "returnByValue": true,
                        "functionDeclaration": "function() { const node = this.nodeType === Node.ELEMENT_NODE ? this : this.parentElement; if (!node || !node.isConnected) { return 'detached'; } if (!node.getClientRects().length) { return 'nolayout'; } node.scrollIntoView({block: 'center', inline: 'center', behavior: 'instant'}); return 'done'; }"
                    }),
                    None,
                )
            }
            "Fetch.continueRequest" | "Fetch.failRequest" | "Fetch.fulfillRequest" => {
                let Some(client_request_id) = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    return PageCdpOutput::client(error(&request, -32602, "requestId is required"));
                };
                let request_id = if self.paused.contains_key(&client_request_id) {
                    client_request_id
                } else {
                    self.resolve_device_request_id(&client_request_id)
                };
                let Some(stage) = self.paused.get(&request_id).copied() else {
                    return PageCdpOutput::client(error(
                        &request,
                        -32602,
                        "requestId is not paused in this session",
                    ));
                };
                if self.pending.values().any(|pending| matches!(&pending.translation,Translation::FetchResume{request_id:id} if id==&request_id)) {
                    return PageCdpOutput::client(error(&request,-32000,"request resume is already pending"));
                }
                let (wire_method, mut wire_params) = match method.as_str() {
                    "Fetch.continueRequest" => {
                        let options = params.as_object().unwrap();
                        if options.len() == 1 {
                            ("Network.interceptContinue", json!({"stage":stage}))
                        } else {
                            if stage != "request"
                                || options.keys().any(|key| {
                                    !["requestId", "url", "method", "headers", "postData"]
                                        .contains(&key.as_str())
                                })
                            {
                                return PageCdpOutput::client(error(
                                    &request,
                                    -32602,
                                    "unsupported request override or response-stage override",
                                ));
                            }
                            let mut native = json!({});
                            for key in ["url", "method", "postData"] {
                                if let Some(value) = params.get(key) {
                                    let Some(text) = value
                                        .as_str()
                                        .filter(|text| text.len() <= MAX_SCREENSHOT_BYTES)
                                    else {
                                        return PageCdpOutput::client(error(
                                            &request,
                                            -32602,
                                            "request override must be a bounded string",
                                        ));
                                    };
                                    if key == "postData" && STANDARD.decode(text).is_err() {
                                        return PageCdpOutput::client(error(
                                            &request,
                                            -32602,
                                            "postData must be base64",
                                        ));
                                    }
                                    native[key] = value.clone();
                                }
                            }
                            if let Some(headers) = params.get("headers") {
                                let Some(headers) = header_object(Some(headers)) else {
                                    return PageCdpOutput::client(error(
                                        &request,
                                        -32602,
                                        "invalid request headers",
                                    ));
                                };
                                native["headers"] = json!(headers);
                            }
                            ("Network.interceptWithRequest", native)
                        }
                    }
                    "Fetch.failRequest" => {
                        if stage != "request" {
                            return PageCdpOutput::client(error(
                                &request,
                                -32602,
                                "failRequest is only valid in request stage",
                            ));
                        }
                        let reason = params
                            .get("errorReason")
                            .and_then(Value::as_str)
                            .unwrap_or("Failed");
                        let error_type = match reason {
                            "Failed" | "ConnectionFailed" | "ConnectionRefused"
                            | "ConnectionReset" | "AddressUnreachable" => "General",
                            "Aborted" | "ConnectionAborted" => "Cancellation",
                            "TimedOut" => "Timeout",
                            "AccessDenied" | "BlockedByClient" | "BlockedByResponse" => {
                                "AccessControl"
                            }
                            _ => {
                                return PageCdpOutput::client(error(
                                    &request,
                                    -32602,
                                    "only verified request failure reasons are supported",
                                ));
                            }
                        };
                        (
                            "Network.interceptRequestWithError",
                            json!({"errorType": error_type}),
                        )
                    }
                    _ => {
                        let Some(code) = params
                            .get("responseCode")
                            .and_then(Value::as_u64)
                            .filter(|c| (100..=599).contains(c))
                        else {
                            return PageCdpOutput::client(error(
                                &request,
                                -32602,
                                "valid responseCode is required",
                            ));
                        };
                        let headers = match header_object(params.get("responseHeaders")) {
                            Some(headers) => headers,
                            None => {
                                return PageCdpOutput::client(error(
                                    &request,
                                    -32602,
                                    "invalid or duplicate response headers",
                                ))
                            }
                        };
                        let body = params.get("body").and_then(Value::as_str).unwrap_or("");
                        if body.len() > MAX_SCREENSHOT_BYTES || STANDARD.decode(body).is_err() {
                            return PageCdpOutput::client(error(
                                &request,
                                -32602,
                                "body must be bounded base64",
                            ));
                        }
                        let mime = headers
                            .get("Content-Type")
                            .or_else(|| headers.get("content-type"))
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream");
                        (
                            if stage == "request" {
                                "Network.interceptRequestWithResponse"
                            } else {
                                "Network.interceptWithResponse"
                            },
                            json!({"content":body,"base64Encoded":true,"mimeType":mime,"status":code,
                            "statusText":params.get("responsePhrase").and_then(Value::as_str).unwrap_or(""),"headers":headers}),
                        )
                    }
                };
                wire_params["requestId"] = json!(request_id);
                self.issue(
                    request,
                    Translation::FetchResume { request_id },
                    wire_method,
                    wire_params,
                    None,
                )
            }
            _ => {
                use super::cdp_debugger::DebuggerCommandAction;
                match self.debugger.translate_command(&method, params) {
                    DebuggerCommandAction::LocalReply(value) => {
                        PageCdpOutput::client(reply(&request, value))
                    }
                    DebuggerCommandAction::Forward {
                        method: wire_method,
                        params: wire_params,
                        followups,
                    } => {
                        let translation = if method == "Debugger.setVariableValue" {
                            Translation::DebuggerSetVariableValue
                        } else if method == "Profiler.stop" {
                            Translation::ProfilerStop
                        } else {
                            Translation::DebuggerForward
                        };
                        let mut out =
                            self.issue(request, translation, &wire_method, wire_params, None);
                        for (f_method, f_params) in followups {
                            self.push_internal_wire(&mut out.wire, &f_method, f_params);
                        }
                        out
                    }
                    DebuggerCommandAction::NotHandled(_) => PageCdpOutput::wire(request),
                }
            }
        }
    }
    pub fn is_usable(&self) -> bool {
        !self.detached
    }

    pub fn incoming(&mut self, message: Value) -> PageCdpOutput {
        if self.detached {
            return PageCdpOutput::default();
        }
        let output = self.incoming_inner(message);
        self.detached = output
            .client
            .iter()
            .any(|message| message["method"] == "Inspector.detached");
        output
    }

    fn incoming_inner(&mut self, message: Value) -> PageCdpOutput {
        if let Some(id) = message
            .get("id")
            .and_then(Value::as_i64)
            .filter(|id| *id < 0)
        {
            let Some(pending) = self.pending.remove(&id) else {
                return PageCdpOutput::default();
            };
            // A retired query cannot destroy or announce a replacement realm,
            // regardless of whether its late response succeeded or failed.
            if !self.context_query_is_current(&pending.translation) {
                return PageCdpOutput::default();
            }
            if pending
                .tree_revision
                .is_some_and(|revision| revision != self.tree_revision)
            {
                if pending.deadline <= Instant::now() {
                    return if matches!(pending.translation, Translation::ContextTree { .. }) {
                        context_mapping_failed()
                    } else {
                        PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "frame tree changed before translation completed",
                        ))
                    };
                }
                // Do not cache any part of a snapshot taken before a navigation.
                // A retry inherits the original absolute deadline.
                return self.issue(
                    pending.request,
                    pending.translation,
                    "Page.getResourceTree",
                    json!({}),
                    Some(pending.deadline),
                );
            }
            if let Some(cause) = message.get("error") {
                if matches!(pending.translation, Translation::ContextTree { .. }) {
                    return context_mapping_failed();
                }
                if let Translation::FetchEnable { stage } = &pending.translation {
                    return self.issue(
                        pending.request,
                        Translation::FetchRollback {
                            cause: cause.clone(),
                        },
                        "Network.removeInterception",
                        json!({"url":".*","stage":stage,"isRegex":true}),
                        Some(pending.deadline),
                    );
                }
                if matches!(pending.translation, Translation::PerformanceStart) {
                    return self.issue(
                        pending.request,
                        Translation::PerformanceRollback {
                            cause: cause.clone(),
                        },
                        "Memory.disable",
                        json!({}),
                        Some(pending.deadline),
                    );
                }
                if let Translation::PerformanceRollback { cause: primary }
                | Translation::FetchRollback { cause: primary } = &pending.translation
                {
                    return PageCdpOutput::client(rollback_failure(
                        &pending.request,
                        primary,
                        Some(cause),
                    ));
                }
                let mut response = json!({"id":pending.request["id"],"error":cause});
                if let Some(session) = pending.request.get("sessionId") {
                    response["sessionId"] = session.clone();
                }
                return PageCdpOutput::client(response);
            }
            let Some(result) = message.get("result") else {
                if matches!(pending.translation, Translation::ContextTree { .. }) {
                    return context_mapping_failed();
                }
                return PageCdpOutput::client(error(
                    &pending.request,
                    -32000,
                    "WebInspector omitted the command result",
                ));
            };
            return match pending.translation {
                Translation::Evaluate => {
                    let mut result = result.clone();
                    self.normalize_runtime_result(&mut result);
                    PageCdpOutput::client(reply(&pending.request, result))
                }
                Translation::EvaluateAwait {
                    return_by_value,
                    generate_preview,
                } => {
                    let mut result = result.clone();
                    self.normalize_runtime_result(&mut result);
                    let was_thrown = result.get("wasThrown").and_then(Value::as_bool) == Some(true);
                    let is_object = result
                        .get("result")
                        .and_then(|r| r.get("type"))
                        .and_then(Value::as_str)
                        == Some("object");
                    let object_id = result
                        .get("result")
                        .and_then(|r| r.get("objectId"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if !was_thrown && is_object {
                        if let Some(object_id) = object_id {
                            let mut call_params = json!({
                                "objectId": object_id,
                                "functionDeclaration": "async function() { return await this; }",
                                "awaitPromise": true,
                                "returnByValue": return_by_value
                            });
                            if let Some(preview) = generate_preview {
                                call_params["generatePreview"] = json!(preview);
                            }
                            return self.issue(
                                pending.request,
                                Translation::EvaluateAwaitSettle,
                                "Runtime.callFunctionOn",
                                call_params,
                                Some(pending.deadline),
                            );
                        }
                    }
                    PageCdpOutput::client(reply(&pending.request, result))
                }
                Translation::EvaluateAwaitSettle => {
                    let mut result = result.clone();
                    self.normalize_runtime_result(&mut result);
                    PageCdpOutput::client(reply(&pending.request, result))
                }
                Translation::GetProperties {
                    accessor_properties_only,
                    non_indexed_properties_only,
                } => {
                    let mut props = result
                        .get("properties")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if accessor_properties_only {
                        props.retain(|p| p.get("get").is_some() || p.get("set").is_some());
                    }
                    if non_indexed_properties_only {
                        props.retain(|p| {
                            !p.get("name").and_then(Value::as_str).is_some_and(|n| {
                                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                            })
                        });
                    }
                    for prop in &mut props {
                        if let Some(obj) = prop.as_object_mut() {
                            obj.entry("configurable".to_string())
                                .or_insert_with(|| json!(false));
                            obj.entry("enumerable".to_string())
                                .or_insert_with(|| json!(false));
                        }
                    }
                    let mut out = json!({"result": props});
                    if let Some(internal) = result.get("internalProperties") {
                        out["internalProperties"] = internal.clone();
                    }
                    PageCdpOutput::client(reply(&pending.request, out))
                }
                Translation::InitScript { identifier } => PageCdpOutput::client(reply(
                    &pending.request,
                    json!({"identifier": identifier}),
                )),
                Translation::InitScriptRemove => {
                    PageCdpOutput::client(reply(&pending.request, json!({})))
                }
                Translation::ContextTree { event, .. } => {
                    let Some(tree) = result.get("frameTree").filter(|tree| valid_tree(tree)) else {
                        return context_mapping_failed();
                    };
                    self.remember_frame_origins(tree);
                    if tree["frame"].get("parentId").is_none() {
                        self.frame_id = tree["frame"]["id"].as_str().map(str::to_owned);
                    }
                    if let Some(frame) = event["params"]["context"]["frameId"].as_str() {
                        if !self.frame_origins.contains_key(frame)
                            && !tree_contains_frame(tree, frame)
                        {
                            if let Some(id) = event["params"]["context"]["id"].as_i64() {
                                self.realms.remove(&id);
                                self.frame_contexts.retain(|_, ctx| *ctx != id);
                            }
                            return PageCdpOutput::default();
                        }
                    }
                    self.page_context_event(event)
                }
                Translation::PerformanceEnable => self.issue(
                    pending.request,
                    Translation::PerformanceStart,
                    "Memory.startTracking",
                    json!({}),
                    Some(pending.deadline),
                ),
                Translation::PerformanceStart => {
                    self.performance_enabled = true;
                    PageCdpOutput::client(reply(&pending.request, json!({})))
                }
                Translation::PerformanceStop => {
                    self.performance_enabled = false;
                    self.memory_metrics = None;
                    self.issue(
                        pending.request,
                        Translation::PerformanceDisable,
                        "Memory.disable",
                        json!({}),
                        Some(pending.deadline),
                    )
                }
                Translation::PerformanceDisable => {
                    PageCdpOutput::client(reply(&pending.request, json!({})))
                }
                Translation::PerformanceRollback { cause } => {
                    PageCdpOutput::client(rollback_failure(&pending.request, &cause, None))
                }
                Translation::Pass => PageCdpOutput::client(reply(&pending.request, result.clone())),
                Translation::FrameTree => {
                    match result.get("frameTree").filter(|tree| valid_tree(tree)) {
                        Some(tree) => {
                            self.remember_frame_origins(tree);
                            self.frame_id = tree["frame"]["id"].as_str().map(str::to_owned);
                            let mut cleaned = clean_frame_tree(tree);
                            prefix_loader_ids_in_tree(&mut cleaned);
                            if self.alias_main_frame_to_target {
                                if let Some(tid) = self.target_id.as_deref() {
                                    alias_root_frame_id(&mut cleaned, tid);
                                }
                            }
                            let mut out = PageCdpOutput::client(reply(
                                &pending.request,
                                json!({"frameTree": cleaned}),
                            ));
                            if self.lifecycle_events_enabled {
                                let frame_id = if self.alias_main_frame_to_target {
                                    self.target_id.as_deref().or(self.frame_id.as_deref())
                                } else {
                                    self.frame_id.as_deref()
                                };
                                let loader_id = tree["frame"]
                                    .get("loaderId")
                                    .and_then(Value::as_str)
                                    .map(prefix_loader_id)
                                    .unwrap_or_else(|| "loader-1".to_owned());
                                if let Some(fid) = frame_id {
                                    for name in
                                        ["commit", "DOMContentLoaded", "load", "networkIdle"]
                                    {
                                        out.client.push(json!({
                                            "method": "Page.lifecycleEvent",
                                            "params": {
                                                "frameId": fid,
                                                "loaderId": loader_id,
                                                "name": name,
                                                "timestamp": 1.0
                                            }
                                        }));
                                    }
                                }
                            }
                            out
                        }
                        None => PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "WebInspector returned an invalid frame tree",
                        )),
                    }
                }
                Translation::NavigateTree { url, frame_id } => {
                    let Some(tree) = result.get("frameTree").filter(|tree| valid_tree(tree)) else {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "navigation requires a real frame tree",
                        ));
                    };
                    let main_id = tree["frame"]["id"].as_str().unwrap().to_owned();
                    self.remember_frame_origins(tree);
                    let effective_frame_id = match frame_id {
                        Some(fid)
                            if self.alias_main_frame_to_target
                                && self.target_id.as_deref() == Some(fid.as_str()) =>
                        {
                            main_id.clone()
                        }
                        Some(fid) => fid,
                        None => main_id.clone(),
                    };
                    let is_main_frame = effective_frame_id == main_id;
                    let context = if !is_main_frame {
                        let context = self
                            .frame_contexts
                            .get(&effective_frame_id)
                            .copied()
                            .filter(|_| tree_contains_frame(tree, &effective_frame_id));
                        let Some(context) = context else {
                            return PageCdpOutput::client(error(
                                &pending.request,
                                -32601,
                                "subframe navigation requires a verified execution-context mapping",
                            ));
                        };
                        Some(context)
                    } else {
                        None
                    };
                    self.frame_id = Some(main_id);
                    let client_frame_id = if self.alias_main_frame_to_target && is_main_frame {
                        self.target_id
                            .as_deref()
                            .unwrap_or(effective_frame_id.as_str())
                            .to_owned()
                    } else {
                        effective_frame_id.clone()
                    };
                    let trimmed = url.trim_start();
                    if trimmed
                        .get(..5)
                        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
                    {
                        return PageCdpOutput::client(reply(
                            &pending.request,
                            json!({
                                "frameId": client_frame_id,
                                "errorText": "Safari blocks a navigation to a data: URL"
                            }),
                        ));
                    }
                    let current_url = find_frame_url(tree, &effective_frame_id).unwrap_or("");
                    let expression = format!(
                        "window.location.assign({})",
                        serde_json::to_string(&url).unwrap()
                    );
                    let mut params = json!({"expression": expression});
                    if let Some(context) = context {
                        params["contextId"] = json!(context);
                    }
                    if let Some(resolved_hash_url) =
                        is_same_document_hash_navigation(current_url, &url)
                    {
                        if is_main_frame {
                            self.last_main_url = Some(resolved_hash_url.clone());
                        }
                        let mut out = PageCdpOutput {
                            wire: Vec::new(),
                            client: vec![
                                json!({
                                    "method": "Page.navigatedWithinDocument",
                                    "params": {
                                        "frameId": client_frame_id,
                                        "url": resolved_hash_url
                                    }
                                }),
                                reply(&pending.request, json!({"frameId": client_frame_id})),
                            ],
                        };
                        self.push_internal_wire(&mut out.wire, "Runtime.evaluate", params);
                        return out;
                    }
                    self.issue(
                        pending.request,
                        Translation::Navigate {
                            frame_id: effective_frame_id,
                            url,
                            is_main_frame,
                        },
                        "Runtime.evaluate",
                        params,
                        Some(pending.deadline),
                    )
                }
                Translation::Navigate {
                    frame_id,
                    url,
                    is_main_frame,
                } => {
                    if result.get("wasThrown").and_then(Value::as_bool) == Some(true)
                        || result.get("exceptionDetails").is_some()
                    {
                        PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "navigation expression failed",
                        ))
                    } else {
                        // Evaluation success is not a navigation commit. Keep the original obligation.
                        self.pending.insert(
                            id,
                            Pending {
                                request: pending.request,
                                translation: Translation::Navigate {
                                    frame_id,
                                    url,
                                    is_main_frame,
                                },
                                deadline: pending.deadline,
                                tree_revision: None,
                            },
                        );
                        PageCdpOutput::default()
                    }
                }
                Translation::NavigationHistory => {
                    let info = result.get("result").and_then(|r| r.get("value"));
                    let href = info
                        .and_then(|v| v.get("href"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or(self.last_main_url.as_deref())
                        .unwrap_or("about:blank");
                    let title = info
                        .and_then(|v| v.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let site_urls: Vec<&str> = info
                        .and_then(|v| v.get("urls"))
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().map(|v| v.as_str().unwrap_or("")).collect())
                        .unwrap_or_default();
                    let site_index = info
                        .and_then(|v| v.get("index"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let raw_len = info
                        .and_then(|v| v.get("length"))
                        .and_then(Value::as_u64)
                        .unwrap_or(1) as usize;
                    let length = raw_len.max(site_urls.len()).max(1);
                    let site_forward = site_urls.len().saturating_sub(1 + site_index);
                    let forward = self.history_forward.max(site_forward).min(length - 1);
                    let index = length - 1 - forward;
                    self.history_index = index;
                    let mut entries: Vec<Value> = (0..length)
                        .map(|i| json!({"id": i, "url": href, "title": ""}))
                        .collect();
                    for (offset, url) in site_urls.iter().enumerate() {
                        if !url.is_empty() {
                            if let Some(pos) = (index + offset).checked_sub(site_index) {
                                if pos < length {
                                    entries[pos]["url"] = json!(url);
                                }
                            }
                        }
                    }
                    entries[index] = json!({"id": index, "url": href, "title": title});
                    PageCdpOutput::client(reply(
                        &pending.request,
                        json!({"currentIndex": index, "entries": entries}),
                    ))
                }
                Translation::GetCookies => {
                    let cookies = result
                        .get("cookies")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().map(webkit_cookie_to_cdp).collect::<Vec<_>>())
                        .unwrap_or_default();
                    PageCdpOutput::client(reply(&pending.request, json!({"cookies": cookies})))
                }
                Translation::SetCookie { single } => {
                    if single {
                        PageCdpOutput::client(reply(&pending.request, json!({"success": true})))
                    } else {
                        PageCdpOutput::client(reply(&pending.request, json!({})))
                    }
                }
                Translation::DeleteCookie => {
                    PageCdpOutput::client(reply(&pending.request, json!({})))
                }
                Translation::DeleteCookieUrl { name } => {
                    let url = result
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    self.issue(
                        pending.request,
                        Translation::DeleteCookie,
                        "Page.deleteCookie",
                        json!({"cookieName": name, "url": url}),
                        Some(pending.deadline),
                    )
                }
                Translation::ClearCookies => {
                    let mut out = PageCdpOutput::client(reply(&pending.request, json!({})));
                    if let Some(cookies) = result.get("cookies").and_then(Value::as_array) {
                        for cookie in cookies {
                            let name = cookie.get("name").and_then(Value::as_str).unwrap_or("");
                            let domain = cookie
                                .get("domain")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim_start_matches('.');
                            let path = cookie
                                .get("path")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("/");
                            let scheme =
                                if cookie.get("secure").and_then(Value::as_bool) == Some(true) {
                                    "https"
                                } else {
                                    "http"
                                };
                            let url = format!("{scheme}://{domain}{path}");
                            self.push_internal_wire(
                                &mut out.wire,
                                "Page.deleteCookie",
                                json!({"cookieName": name, "url": url}),
                            );
                        }
                    }
                    out
                }
                Translation::EmulateNetworkConditions { params } => {
                    self.network_conditions = if params.as_object().is_some_and(|o| o.is_empty()) {
                        None
                    } else {
                        Some(params)
                    };
                    PageCdpOutput::client(reply(&pending.request, json!({})))
                }
                Translation::DescribeNode { object_id } => {
                    let Some(info) = result
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .filter(|v| v.is_object())
                    else {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "Node is detached from document",
                        ));
                    };
                    if self.described_nodes.len() >= MAX_REQUESTS {
                        self.described_nodes.clear();
                    }
                    let backend_node_id = self.next_described_node_id;
                    self.next_described_node_id = self.next_described_node_id.saturating_add(1);
                    self.described_nodes
                        .insert(backend_node_id, object_id.clone());
                    let node = json!({
                        "nodeId": 0,
                        "backendNodeId": backend_node_id,
                        "nodeType": info.get("nodeType").and_then(Value::as_i64).unwrap_or(1),
                        "nodeName": info.get("nodeName").and_then(Value::as_str).unwrap_or(""),
                        "localName": info.get("localName").and_then(Value::as_str).unwrap_or(""),
                        "nodeValue": "",
                        "childNodeCount": 0,
                        "attributes": []
                    });
                    if info.get("isFrame").and_then(Value::as_bool) == Some(true) {
                        let name = info
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let url = info
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let index = info
                            .get("index")
                            .and_then(Value::as_i64)
                            .filter(|&i| i >= 0)
                            .map(|i| i as usize);
                        return self.issue(
                            pending.request,
                            Translation::DescribeNodeFrameTree {
                                node,
                                object_id,
                                name,
                                url,
                                index,
                            },
                            "Page.getResourceTree",
                            json!({}),
                            Some(pending.deadline),
                        );
                    }
                    PageCdpOutput::client(reply(&pending.request, json!({"node": node})))
                }
                Translation::DescribeNodeFrameTree {
                    mut node,
                    object_id,
                    name,
                    url,
                    index,
                } => {
                    if let Some(tree) = result.get("frameTree").filter(|t| valid_tree(t)) {
                        let matched = find_frame_in_tree(tree, &name, &url).or_else(|| {
                            let owner = self.frame_of_object(&object_id)?;
                            child_frame_at(tree, &owner, index?)
                        });
                        if let Some(fid) = matched {
                            node["frameId"] = json!(self.to_client_frame_id(&fid));
                        }
                    }
                    PageCdpOutput::client(reply(&pending.request, json!({"node": node})))
                }
                Translation::ResolveDescribedNode => {
                    let Some(mut remote_object) = result
                        .get("result")
                        .filter(|v| v.is_object() && v.get("objectId").is_some())
                        .cloned()
                    else {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "No node with given id found",
                        ));
                    };
                    if let Some(obj) = remote_object.as_object_mut() {
                        obj.entry("subtype".to_string())
                            .or_insert_with(|| json!("node"));
                    }
                    PageCdpOutput::client(reply(&pending.request, json!({"object": remote_object})))
                }
                Translation::GetBoxModel => {
                    let Some(b) = result
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .filter(|v| v.is_object())
                    else {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "Could not compute box model.",
                        ));
                    };
                    let num = |k: &str| b.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                    let (left, top, right, bottom) =
                        (num("left"), num("top"), num("right"), num("bottom"));
                    let (mt, mr, mb, ml) = (num("mt"), num("mr"), num("mb"), num("ml"));
                    let (bt, br, bb, bl) = (num("bt"), num("br"), num("bb"), num("bl"));
                    let (pt, pr, pb, pl) = (num("pt"), num("pr"), num("pb"), num("pl"));
                    let quad = |l: f64, t: f64, r: f64, bo: f64| json!([l, t, r, t, r, bo, l, bo]);
                    PageCdpOutput::client(reply(
                        &pending.request,
                        json!({
                            "model": {
                                "content": quad(left + bl + pl, top + bt + pt, right - br - pr, bottom - bb - pb),
                                "padding": quad(left + bl, top + bt, right - br, bottom - bb),
                                "border": quad(left, top, right, bottom),
                                "margin": quad(left - ml, top - mt, right + mr, bottom + mb),
                                "width": num("width") as i64,
                                "height": num("height") as i64
                            }
                        }),
                    ))
                }
                Translation::ScrollIntoView => {
                    match result
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .and_then(Value::as_str)
                    {
                        Some("done") => PageCdpOutput::client(reply(&pending.request, json!({}))),
                        Some("detached") => PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "Node is detached from document",
                        )),
                        Some("nolayout") => PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "Node does not have a layout object",
                        )),
                        _ => PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "the device did not scroll the node into view",
                        )),
                    }
                }
                Translation::Viewport => {
                    let Some(rect) = result
                        .get("result")
                        .and_then(|value| value.get("value"))
                        .and_then(screenshot_rect)
                    else {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "device did not report its viewport",
                        ));
                    };
                    self.issue(
                        pending.request,
                        Translation::Screenshot,
                        "Page.snapshotRect",
                        rect,
                        Some(pending.deadline),
                    )
                }
                Translation::Screenshot => {
                    let Some(data) = result
                        .get("dataURL")
                        .and_then(Value::as_str)
                        .and_then(|data| data.strip_prefix("data:image/png;base64,"))
                    else {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "WebInspector did not return a PNG data URL",
                        ));
                    };
                    if data.len() > MAX_SCREENSHOT_BYTES {
                        return PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "screenshot exceeds budget",
                        ));
                    }
                    match STANDARD.decode(data) {
                        Ok(bytes) if valid_png(&bytes) => {
                            PageCdpOutput::client(reply(&pending.request, json!({"data":data})))
                        }
                        _ => PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "invalid PNG base64 data",
                        )),
                    }
                }
                Translation::FetchAdd { stage } => self.issue(
                    pending.request,
                    Translation::FetchEnable { stage },
                    "Network.setInterceptionEnabled",
                    json!({"enabled":true}),
                    Some(pending.deadline),
                ),
                Translation::FetchEnable { stage } => {
                    self.fetch_enabled = true;
                    let rule = json!({"url":".*","stage":stage,"isRegex":true});
                    if !self.fetch_rules.iter().any(|existing| existing == &rule) {
                        self.fetch_rules.push(rule);
                    }
                    self.fetch_stage = Some(stage);
                    PageCdpOutput::client(reply(&pending.request, result.clone()))
                }
                Translation::FetchDisable => {
                    self.fetch_enabled = false;
                    self.fetch_rules.clear();
                    self.paused.clear();
                    self.request_meta.clear();
                    let stage = self
                        .fetch_stage
                        .take()
                        .expect("enabled interception has a stage");
                    self.issue(
                        pending.request,
                        Translation::FetchRemove,
                        "Network.removeInterception",
                        json!({"url":".*","stage":stage,"isRegex":true}),
                        Some(pending.deadline),
                    )
                }
                Translation::FetchRemove => {
                    PageCdpOutput::client(reply(&pending.request, result.clone()))
                }
                Translation::FetchRollback { cause } => {
                    PageCdpOutput::client(rollback_failure(&pending.request, &cause, None))
                }
                Translation::FetchResume { request_id } => {
                    self.paused.remove(&request_id);
                    PageCdpOutput::client(reply(&pending.request, result.clone()))
                }
                Translation::InputDispatch => {
                    if result.get("wasThrown").and_then(Value::as_bool) == Some(true)
                        || result.get("exceptionDetails").is_some()
                    {
                        PageCdpOutput::client(error(
                            &pending.request,
                            -32000,
                            "input dispatch expression failed",
                        ))
                    } else {
                        PageCdpOutput::client(reply(&pending.request, json!({})))
                    }
                }
                Translation::DebuggerForward => {
                    PageCdpOutput::client(reply(&pending.request, result.clone()))
                }
                Translation::DebuggerSetVariableValue => {
                    match super::cdp_debugger::DebuggerAdapter::translate_set_variable_value_reply(
                        &message,
                    ) {
                        Ok(value) => PageCdpOutput::client(reply(&pending.request, value)),
                        Err(err_obj) => {
                            let code = err_obj
                                .get("code")
                                .and_then(Value::as_i64)
                                .and_then(|c| i32::try_from(c).ok())
                                .unwrap_or(-32000);
                            let msg = err_obj
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("could not assign variable value");
                            PageCdpOutput::client(error(&pending.request, code, msg))
                        }
                    }
                }
                Translation::ProfilerStop => {
                    let payload = if result.get("profile").is_some() {
                        result.clone()
                    } else {
                        json!({
                            "profile": {
                                "nodes": [],
                                "startTime": 0,
                                "endTime": 0,
                                "samples": [],
                                "timeDeltas": []
                            }
                        })
                    };
                    PageCdpOutput::client(reply(&pending.request, payload))
                }
            };
        }
        if self.pending_runtime_enable.is_some()
            && message.get("id").and_then(Value::as_u64) == self.pending_runtime_enable
        {
            self.pending_runtime_enable = None;
            let mut client = Vec::new();
            let mut ctx_ids: Vec<i64> = self
                .announced_context_events
                .keys()
                .copied()
                .filter(|id| !self.runtime_emitted_contexts.contains(id))
                .collect();
            ctx_ids.sort_unstable();
            for ctx_id in ctx_ids {
                if let Some(event) = self.announced_context_events.get(&ctx_id) {
                    client.push(event.clone());
                    self.runtime_emitted_contexts.insert(ctx_id);
                }
            }
            let mut wire = Vec::new();
            if message.get("result").is_some() && self.next_id >= i64::MIN + 2 {
                if !self.console_enabled {
                    self.console_enabled = true;
                    self.push_internal_wire(&mut wire, "Console.enable", json!({}));
                }
                if !self.page_enabled && self.realms.is_empty() {
                    self.page_enabled = true;
                    for method in ["Page.enable", "Runtime.disable", "Runtime.enable"] {
                        self.push_internal_wire(&mut wire, method, json!({}));
                    }
                }
            }
            client.push(message);
            return PageCdpOutput { wire, client };
        }
        let mut message = message;
        if message.get("id").is_some() && message.get("result").is_some() {
            self.normalize_runtime_result(&mut message["result"]);
        }
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let method = method.as_str();
        if method == "Target.targetCreated" {
            if let Some(info) = message
                .get("params")
                .and_then(|p| p.get("targetInfo"))
                .and_then(Value::as_object)
            {
                if info.get("isProvisional").and_then(Value::as_bool) == Some(true)
                    && info
                        .get("type")
                        .and_then(Value::as_str)
                        .map_or(true, |kind| kind == "page")
                {
                    if let Some(tid) = info.get("targetId").and_then(Value::as_str) {
                        self.provisional_target_id = Some(tid.to_owned());
                    }
                }
            }
            return PageCdpOutput::default();
        }
        if method == "Target.targetDestroyed" {
            if let Some(tid) = message
                .get("params")
                .and_then(|p| p.get("targetId"))
                .and_then(Value::as_str)
            {
                if self.provisional_target_id.as_deref() == Some(tid) {
                    self.provisional_target_id = None;
                }
            }
            return PageCdpOutput::default();
        }
        if matches!(
            method,
            "Page.defaultUserPreferencesDidChange"
                | "CSS.nodeLayoutFlagsChanged"
                | "DOM.willDestroyDOMNode"
        ) {
            return PageCdpOutput::default();
        }
        if method == "Target.didCommitProvisionalTarget" {
            let is_page = message
                .get("params")
                .and_then(|p| p.get("newTargetId"))
                .and_then(Value::as_str)
                .is_some_and(|id| !id.starts_with("frame-"));
            if !is_page {
                return PageCdpOutput::default();
            }
            self.tree_revision = self.tree_revision.wrapping_add(1);
            self.frame_id = None;
            self.provisional_target_id = None;
            self.process_swapped_awaiting_main_frame = true;
            self.frame_origins.clear();
            self.frame_contexts.clear();
            self.announced_contexts.clear();
            self.announced_context_events.clear();
            self.runtime_emitted_contexts.clear();
            self.realms.clear();
            self.isolated_world_frames.clear();
            self.isolated_world_names.clear();
            self.announced_worlds.clear();
            self.document_request_ids.clear();
            self.document_request_device_ids.clear();
            self.request_meta.clear();
            self.paused.clear();
            self.described_nodes.clear();
            for epoch in self.frame_epochs.values_mut() {
                *epoch = epoch.wrapping_add(1);
            }
            let mut wire = Vec::new();
            for (enabled, domain_method) in [
                (self.page_enabled, "Page.enable"),
                (self.runtime_enabled, "Runtime.enable"),
                (self.network_enabled, "Network.enable"),
                (self.console_enabled, "Console.enable"),
            ] {
                if enabled {
                    self.push_internal_wire(&mut wire, domain_method, json!({}));
                }
            }
            if self.page_enabled || !self.init_scripts.is_empty() || !self.bindings.is_empty() {
                let source = self.compose_bootstrap_script();
                self.push_internal_wire(
                    &mut wire,
                    "Page.setBootstrapScript",
                    json!({"source": source}),
                );
            }
            if self.fetch_enabled {
                let rules = self.fetch_rules.clone();
                for rule in rules {
                    self.push_internal_wire(&mut wire, "Network.addInterception", rule);
                }
                self.push_internal_wire(
                    &mut wire,
                    "Network.setInterceptionEnabled",
                    json!({"enabled": true}),
                );
            }
            if self.debugger.enabled {
                self.push_internal_wire(&mut wire, "Debugger.enable", json!({}));
                self.push_internal_wire(
                    &mut wire,
                    "Debugger.setBreakpointsActive",
                    json!({"active": self.debugger.breakpoints_active}),
                );
                self.push_internal_wire(
                    &mut wire,
                    "Debugger.setPauseOnDebuggerStatements",
                    json!({"enabled": self.debugger.breakpoints_active}),
                );
            }
            return PageCdpOutput {
                wire,
                client: vec![json!({"method": "Runtime.executionContextsCleared", "params": {}})],
            };
        }
        if method == "Memory.trackingUpdate"
            && (self.performance_enabled || self.performance_changing())
        {
            if let Some(metrics) = memory_metrics(&message["params"]["event"]) {
                self.memory_metrics = Some(metrics.clone());
                return PageCdpOutput::client(json!({"method":"Performance.metrics", "params":{
                    "metrics":metrics,"title":"WebKit memory allocation sample"
                }}));
            }
        }
        if method == "Runtime.executionContextCreated" {
            let context = &message["params"]["context"];
            if matches!(
                context["type"].as_str(),
                Some("normal" | "user" | "internal")
            ) {
                if let (Some(frame), Some(id)) =
                    (context["frameId"].as_str(), context["id"].as_i64())
                {
                    if self
                        .realms
                        .get(&id)
                        .is_some_and(|(owner, _)| owner == frame)
                    {
                        return PageCdpOutput::default();
                    }
                    if self.realms.len() < MAX_PENDING && !self.realms.contains_key(&id) {
                        if self.frame_epochs.len() >= MAX_REQUESTS
                            && !self.frame_epochs.contains_key(frame)
                        {
                            return context_mapping_failed();
                        }
                        if context["type"] == "normal" {
                            if let Some(old_id) = self.frame_contexts.insert(frame.to_owned(), id) {
                                self.realms.remove(&old_id);
                                self.announced_contexts.remove(&old_id);
                            }
                        }
                        let Some(serial) = self.next_realm_serial.checked_add(1) else {
                            return context_mapping_failed();
                        };
                        if self.seen_realm_ids.len() >= MAX_REQUESTS
                            && !self.seen_realm_ids.contains(&id)
                        {
                            return context_mapping_failed();
                        }
                        if !self.seen_realm_ids.insert(id) {
                            self.reused_realm_ids.insert(id);
                        }
                        self.next_realm_serial = serial;
                        self.realms.insert(id, (frame.to_owned(), serial));
                        if self.frame_epochs.len() < MAX_REQUESTS
                            || self.frame_epochs.contains_key(frame)
                        {
                            self.frame_epochs.entry(frame.to_owned()).or_insert(0);
                        }
                        if self.frame_origins.contains_key(frame) {
                            return self.page_context_event(message);
                        }
                        if self.pending.len() >= MAX_PENDING {
                            return context_mapping_failed();
                        }
                        let epoch = self.frame_epochs.get(frame).copied().unwrap_or(0);
                        return self.issue(
                            message.clone(),
                            Translation::ContextTree {
                                event: message,
                                epoch,
                                serial,
                            },
                            "Page.getResourceTree",
                            json!({}),
                            None,
                        );
                    }
                }
                return context_mapping_failed();
            }
            // Unknown future world types have no verified CDP mapping.
            return PageCdpOutput::default();
        }
        if method == "Runtime.executionContextsCleared" {
            self.tree_revision = self.tree_revision.wrapping_add(1);
            self.frame_origins.clear();
            self.frame_contexts.clear();
            self.announced_contexts.clear();
            self.announced_context_events.clear();
            self.runtime_emitted_contexts.clear();
            self.realms.clear();
            self.isolated_world_frames.clear();
            self.isolated_world_names.clear();
            self.announced_worlds.clear();
            for epoch in self.frame_epochs.values_mut() {
                *epoch = epoch.wrapping_add(1);
            }
        }
        if method == "Runtime.executionContextDestroyed" {
            if let Some(id) = message["params"]["executionContextId"].as_i64() {
                self.realms.remove(&id);
                self.frame_contexts.retain(|_, context| *context != id);
                self.announced_context_events.remove(&id);
                self.runtime_emitted_contexts.remove(&id);
                if self.announced_contexts.remove(&id).is_none() {
                    return PageCdpOutput::default();
                }
            } else {
                return context_mapping_failed();
            }
        }
        if method == "Console.messageAdded" {
            if let Some(binding_event) = self.binding_event_from_console(&message) {
                return PageCdpOutput::client(binding_event);
            }
            let translated = self.console_event(&message);
            let mut output = PageCdpOutput::client(message);
            output.client.extend(translated);
            return output;
        }
        if method == "Page.frameNavigated" || method == "Page.navigatedWithinDocument" {
            self.tree_revision = self.tree_revision.wrapping_add(1);
            let frame = message.get("params").and_then(|params| params.get("frame"));
            let frame_id = frame
                .and_then(|frame| frame.get("id"))
                .and_then(Value::as_str)
                .or_else(|| message["params"]["frameId"].as_str())
                .map(str::to_owned);
            let url = frame
                .and_then(|frame| frame.get("url"))
                .and_then(Value::as_str)
                .or_else(|| message["params"]["url"].as_str())
                .map(str::to_owned);
            let is_frame_navigated = method == "Page.frameNavigated";
            let is_root_event = frame.is_some_and(|f| f.get("parentId").is_none())
                || (!is_frame_navigated
                    && frame_id.as_deref().is_some_and(|fid| {
                        self.frame_id.as_deref() == Some(fid)
                            || self.target_id.as_deref() == Some(fid)
                    }));
            let is_main_frame = is_root_event
                && (self.frame_id.is_none()
                    || self.frame_id.as_deref() == frame_id.as_deref()
                    || (self.alias_main_frame_to_target
                        && self.target_id.as_deref() == frame_id.as_deref())
                    || self.process_swapped_awaiting_main_frame);
            if is_frame_navigated && is_main_frame {
                self.frame_id = frame_id.clone();
                self.process_swapped_awaiting_main_frame = false;
                if let Some(u) = &url {
                    self.last_main_url = Some(u.clone());
                }
                if self.history_walking {
                    self.history_walking = false;
                } else {
                    self.history_forward = 0;
                }
            } else if !is_frame_navigated && is_main_frame {
                if let Some(u) = &url {
                    self.last_main_url = Some(u.clone());
                }
            }
            let ids: Vec<_> = self
                .pending
                .iter()
                .filter_map(|(id, pending)| match &pending.translation {
                    Translation::Navigate {
                        frame_id: expected,
                        is_main_frame: expected_main,
                        ..
                    } if (is_main_frame && *expected_main)
                        || (frame_id.as_deref() == Some(expected.as_str())) =>
                    {
                        Some(*id)
                    }
                    _ => None,
                })
                .collect();
            let mut output = PageCdpOutput::default();
            if is_frame_navigated {
                if let Some(fid) = frame_id.as_deref() {
                    let retired = if is_main_frame {
                        self.frame_epochs.keys().cloned().collect::<Vec<_>>()
                    } else {
                        vec![fid.to_owned()]
                    };
                    if is_main_frame {
                        self.frame_origins.clear();
                    } else {
                        self.frame_origins.remove(fid);
                    }
                    for retired in retired {
                        output.client.extend(self.retire_frame(&retired));
                    }
                    if let Some(origin) = frame.and_then(|frame| frame["securityOrigin"].as_str()) {
                        if self.frame_origins.len() < MAX_REQUESTS {
                            self.frame_origins.insert(fid.to_owned(), origin.to_owned());
                        }
                    }
                }
            }
            for id in ids {
                let pending = self.pending.remove(&id).unwrap();
                let raw_fid = frame_id.as_deref().unwrap_or("");
                let client_frame_id = if self.alias_main_frame_to_target && is_main_frame {
                    self.target_id.as_deref().unwrap_or(raw_fid)
                } else {
                    raw_fid
                };
                let mut result = json!({"frameId": client_frame_id});
                if is_frame_navigated {
                    if let Some(loader) = frame
                        .and_then(|frame| frame.get("loaderId"))
                        .and_then(Value::as_str)
                    {
                        result["loaderId"] = json!(prefix_loader_id(loader));
                    }
                }
                output.client.push(reply(&pending.request, result));
            }
            let mut client_message = message;
            self.to_client_ids(&mut client_message);
            if self.alias_main_frame_to_target && is_main_frame {
                if let Some(tid) = self.target_id.as_deref() {
                    if let Some(f) = client_message
                        .get_mut("params")
                        .and_then(|p| p.get_mut("frame"))
                        .and_then(Value::as_object_mut)
                    {
                        f.insert("id".to_string(), json!(tid));
                    }
                    if client_message
                        .get("params")
                        .and_then(|p| p.get("frameId"))
                        .is_some()
                    {
                        client_message["params"]["frameId"] = json!(tid);
                    }
                }
            }
            let lifecycle_frame_id = client_message
                .get("params")
                .and_then(|p| p.get("frame"))
                .and_then(|f| f.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let lifecycle_loader_id = client_message
                .get("params")
                .and_then(|p| p.get("frame"))
                .and_then(|f| f.get("loaderId"))
                .and_then(Value::as_str)
                .unwrap_or("loader-1")
                .to_owned();
            output.client.push(client_message);
            if self.lifecycle_events_enabled && is_frame_navigated {
                if let Some(fid) = lifecycle_frame_id {
                    for name in ["commit", "DOMContentLoaded", "load", "networkIdle"] {
                        output.client.push(json!({
                            "method": "Page.lifecycleEvent",
                            "params": {
                                "frameId": fid,
                                "loaderId": lifecycle_loader_id,
                                "name": name,
                                "timestamp": 1.0
                            }
                        }));
                    }
                }
            }
            return output;
        }
        if method == "Page.frameDetached" {
            self.tree_revision = self.tree_revision.wrapping_add(1);
            let mut destroyed = Vec::new();
            if let Some(frame) = message["params"]["frameId"].as_str() {
                self.frame_origins.remove(frame);
                destroyed = self.retire_frame(frame);
            }
            if let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) {
                if !params.contains_key("reason") {
                    params.insert("reason".into(), json!("remove"));
                }
            }
            let mut output = PageCdpOutput::default();
            output.client.extend(destroyed);
            output.client.push(message);
            return output;
        }
        if method == "Network.requestWillBeSent" {
            if let Some(id) = message["params"]["requestId"].as_str().map(str::to_owned) {
                if self.request_meta.len() >= MAX_REQUESTS {
                    self.request_meta.clear();
                }
                let previous_nav = if message["params"].get("redirectResponse").is_some() {
                    self.request_meta
                        .get(&id)
                        .and_then(|m| m.get("_navPendingId"))
                        .and_then(Value::as_i64)
                } else {
                    None
                };
                let mut meta = message["params"].clone();
                let req_type = message["params"].get("type").and_then(Value::as_str);
                let req_frame = message["params"].get("frameId").and_then(Value::as_str);
                let is_top_document = req_type == Some("Document")
                    && (self.provisional_target_id.is_some()
                        || self.process_swapped_awaiting_main_frame
                        || req_frame.is_some_and(|rf| {
                            self.frame_id.as_deref() == Some(rf)
                                || (self.alias_main_frame_to_target
                                    && self.target_id.as_deref() == Some(rf))
                        }));
                let nav_id = previous_nav.or_else(|| {
                    if is_top_document {
                        self.pending
                            .iter()
                            .filter(|(_, p)| {
                                matches!(
                                    p.translation,
                                    Translation::Navigate {
                                        is_main_frame: true,
                                        ..
                                    }
                                )
                            })
                            .map(|(pid, _)| *pid)
                            .min()
                    } else {
                        None
                    }
                });
                if let Some(nav_id) = nav_id {
                    meta["_navPendingId"] = json!(nav_id);
                }
                self.request_meta.insert(id.clone(), meta);
                if req_type == Some("Document") {
                    if let Some(loader_id) = message["params"]
                        .get("loaderId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if self.document_request_ids.len() >= MAX_REQUESTS {
                            self.document_request_ids.clear();
                            self.document_request_device_ids.clear();
                        }
                        let client_loader = prefix_loader_id(loader_id);
                        self.document_request_ids
                            .insert(id.clone(), client_loader.clone());
                        self.document_request_device_ids.insert(client_loader, id);
                    }
                }
            }
            if let Some(fid) = message
                .get("params")
                .and_then(|p| p.get("frameId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                let client_fid = self.to_client_frame_id(&fid).to_owned();
                message["params"]["frameId"] = json!(client_fid);
            }
            self.to_client_ids(&mut message);
            return PageCdpOutput::client(message);
        }
        if matches!(method, "Network.loadingFinished" | "Network.loadingFailed") {
            let mut client_replies = Vec::new();
            if let Some(id) = message["params"]["requestId"].as_str().map(str::to_owned) {
                if method == "Network.loadingFailed" {
                    let nav_pending_id = self
                        .request_meta
                        .get(&id)
                        .and_then(|m| m.get("_navPendingId"))
                        .and_then(Value::as_i64);
                    if let Some(nav_id) = nav_pending_id {
                        if let Some(pending) = self.pending.remove(&nav_id) {
                            let error_text =
                                if message["params"].get("canceled").and_then(Value::as_bool)
                                    == Some(true)
                                {
                                    "net::ERR_ABORTED"
                                } else {
                                    message["params"]
                                        .get("errorText")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("net::ERR_FAILED")
                                };
                            let frame_id = match pending.translation {
                                Translation::Navigate { frame_id, .. } => frame_id,
                                _ => self.frame_id.clone().unwrap_or_default(),
                            };
                            let client_frame = self.to_client_frame_id(&frame_id).to_owned();
                            client_replies.push(reply(
                                &pending.request,
                                json!({"frameId": client_frame, "errorText": error_text}),
                            ));
                        }
                    }
                }
                self.request_meta.remove(&id);
                self.paused.remove(&id);
            }
            self.to_client_ids(&mut message);
            client_replies.push(message);
            return PageCdpOutput {
                wire: Vec::new(),
                client: client_replies,
            };
        }
        if (self.fetch_enabled
            || self
                .pending
                .values()
                .any(|p| matches!(p.translation, Translation::FetchEnable { .. })))
            && matches!(
                method,
                "Network.requestIntercepted" | "Network.responseIntercepted"
            )
        {
            let params = &message["params"];
            let Some(id) = params["requestId"].as_str() else {
                return PageCdpOutput::client(message);
            };
            let Some(meta) = self.request_meta.get(id) else {
                return PageCdpOutput::client(message);
            };
            let Some(raw_frame_id) = meta["frameId"].as_str() else {
                return PageCdpOutput::client(message);
            };
            if self.paused.len() >= MAX_REQUESTS {
                return PageCdpOutput::client(
                    json!({"method":"Inspector.detached","params":{"reason":"Fetch paused-request budget exceeded"}}),
                );
            }
            let stage = if method == "Network.requestIntercepted" {
                "request"
            } else {
                "response"
            };
            let request = if stage == "request" {
                params.get("request")
            } else {
                meta.get("request")
            };
            let Some(request) = request.filter(|request| request.is_object()) else {
                return PageCdpOutput::client(message);
            };
            let client_request_id = self
                .document_request_ids
                .get(id)
                .map(String::as_str)
                .unwrap_or(id);
            let client_frame_id = self.to_client_frame_id(raw_frame_id);
            let mut paused = json!({"requestId":client_request_id,"networkId":client_request_id,"frameId":client_frame_id,"request":request,"resourceType":meta.get("type").and_then(Value::as_str).unwrap_or("Other")});
            if stage == "response" {
                let response = &params["response"];
                paused["responseStatusCode"] = response["status"].clone();
                paused["responseStatusText"] = response["statusText"].clone();
                paused["responseHeaders"] = json!(response["headers"]
                    .as_object()
                    .map(|headers| headers
                        .iter()
                        .map(|(name, value)| json!({"name":name,"value":value}))
                        .collect::<Vec<_>>())
                    .unwrap_or_default());
            }
            self.paused.insert(id.to_owned(), stage);
            return PageCdpOutput::client(json!({"method":"Fetch.requestPaused","params":paused}));
        }
        if method.starts_with("Network.") {
            if let Some(fid) = message
                .get("params")
                .and_then(|p| p.get("frameId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                let client_fid = self.to_client_frame_id(&fid).to_owned();
                message["params"]["frameId"] = json!(client_fid);
            }
            self.to_client_ids(&mut message);
        }
        if method.starts_with("Debugger.") {
            if let Some(ctx_id) = self
                .frame_id
                .as_deref()
                .and_then(|fid| self.frame_contexts.get(fid).copied())
            {
                self.debugger.set_default_execution_context_id(ctx_id);
            }
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            let events = self.debugger.translate_event(method, params);
            return PageCdpOutput {
                wire: Vec::new(),
                client: events
                    .into_iter()
                    .map(|(m, p)| json!({"method": m, "params": p}))
                    .collect(),
            };
        }
        PageCdpOutput::client(message)
    }
    fn binding_event_from_console(&mut self, message: &Value) -> Option<Value> {
        let console_message = message.get("params")?.get("message")?;
        if console_message.get("source").and_then(Value::as_str) != Some("console-api") {
            return None;
        }
        let parameters = console_message.get("parameters")?.as_array()?;
        if parameters.len() != 4
            || parameters[0].get("value").and_then(Value::as_str) != Some(BINDING_MARKER)
        {
            return None;
        }
        let name = parameters[1]
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let payload = parameters[2]
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("");
        if name == HISTORY_BINDING {
            let kind = parameters[3]
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("");
            self.history_walking = false;
            if kind == "pushState" {
                self.history_forward = 0;
            }
            self.last_main_url = Some(payload.to_owned());
            let frame_id = self
                .frame_id
                .as_deref()
                .map(|fid| self.to_client_frame_id(fid))
                .or(self.target_id.as_deref())
                .unwrap_or("");
            return Some(json!({
                "method": "Page.navigatedWithinDocument",
                "params": {
                    "frameId": frame_id,
                    "url": payload
                }
            }));
        }
        let execution_context_id =
            parameters[3]
                .get("value")
                .and_then(Value::as_i64)
                .or_else(|| {
                    self.frame_id
                        .as_deref()
                        .and_then(|f| self.frame_contexts.get(f).copied())
                });
        let mut params = json!({
            "name": name,
            "payload": payload
        });
        if let Some(ctx_id) = execution_context_id {
            params["executionContextId"] = json!(ctx_id);
        }
        Some(json!({
            "method": "Runtime.bindingCalled",
            "params": params
        }))
    }
    pub fn expired(&mut self) -> Vec<Value> {
        let now = Instant::now();
        let ids: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(id, pending)| (pending.deadline <= now).then_some(*id))
            .collect();
        let output: Vec<_> = ids
            .into_iter()
            .filter_map(|id| {
                let pending = self.pending.remove(&id).unwrap();
                if !self.context_query_is_current(&pending.translation) {
                    return None;
                }
                if matches!(pending.translation, Translation::ContextTree { .. }) {
                    return Some(context_mapping_failed().client.remove(0));
                }
                if let Translation::PerformanceRollback { cause }
                | Translation::FetchRollback { cause } = &pending.translation
                {
                    return Some(rollback_failure(
                        &pending.request,
                        cause,
                        Some(&json!({"code":-32000,"message":"native rollback deadline elapsed"})),
                    ));
                }
                Some(error(
                    &pending.request,
                    -32000,
                    "WebInspector translation deadline elapsed",
                ))
            })
            .collect();
        self.detached |= output
            .iter()
            .any(|message| message["method"] == "Inspector.detached");
        output
    }
}
fn prefix_loader_id(id: &str) -> String {
    if id.is_empty() || id.starts_with(LOADER_ID_PREFIX) {
        id.to_owned()
    } else {
        format!("{LOADER_ID_PREFIX}{id}")
    }
}

fn prefix_loader_ids_in_frame_node(frame: &mut Value) {
    if let Some(obj) = frame.as_object_mut() {
        if let Some(loader) = obj.get("loaderId").and_then(Value::as_str) {
            let prefixed = prefix_loader_id(loader);
            if prefixed != loader {
                obj.insert("loaderId".to_string(), json!(prefixed));
            }
        }
    }
}

fn prefix_loader_ids_in_tree(tree: &mut Value) {
    if let Some(frame) = tree.get_mut("frame") {
        prefix_loader_ids_in_frame_node(frame);
    }
    if let Some(children) = tree.get_mut("childFrames").and_then(Value::as_array_mut) {
        for child in children {
            prefix_loader_ids_in_tree(child);
        }
    }
}

fn binding_install_script(name: &str, context_id: Option<i64>) -> String {
    let name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_owned());
    let marker_json = serde_json::to_string(BINDING_MARKER).unwrap();
    let ctx_json = match context_id {
        Some(id) => id.to_string(),
        None => "null".to_owned(),
    };
    format!(
        "globalThis[{name_json}] = function (payload) {{ console.debug({marker_json}, {name_json}, String(payload), {ctx_json}); }};"
    )
}

fn translate_user_gesture(params: &mut Value) {
    if let Some(obj) = params.as_object_mut() {
        if let Some(gesture) = obj.remove("userGesture") {
            let flag = gesture.as_bool().unwrap_or(false);
            obj.insert("emulateUserGesture".to_string(), json!(flag));
        }
    }
}

fn normalize_remote_object_subtype(object: &mut Value) {
    let Some(obj) = object.as_object_mut() else {
        return;
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") || obj.contains_key("subtype") {
        return;
    }
    let subtype = match obj.get("className").and_then(Value::as_str) {
        Some("Promise") => "promise",
        Some("Array") => "array",
        Some("Date") => "date",
        Some("RegExp") => "regexp",
        Some("Map") => "map",
        Some("Set") => "set",
        Some("WeakMap") => "weakmap",
        Some("WeakSet") => "weakset",
        Some("Proxy") => "proxy",
        Some("ArrayBuffer") => "arraybuffer",
        Some("DataView") => "dataview",
        Some(
            "Error" | "EvalError" | "RangeError" | "ReferenceError" | "SyntaxError" | "TypeError"
            | "URIError" | "AggregateError",
        ) => "error",
        Some(
            "Int8Array" | "Uint8Array" | "Uint8ClampedArray" | "Int16Array" | "Uint16Array"
            | "Int32Array" | "Uint32Array" | "Float32Array" | "Float64Array" | "BigInt64Array"
            | "BigUint64Array",
        ) => "typedarray",
        _ => return,
    };
    obj.insert("subtype".to_string(), json!(subtype));
}

fn synthesize_exception_details(result: &mut Value, exception_id: i64) {
    let exception = result.get("result").cloned().unwrap_or(Value::Null);
    let top_frame = result
        .get("stackTrace")
        .and_then(|st| st.get("callFrames"))
        .and_then(Value::as_array)
        .and_then(|frames| frames.first());
    let line_number = result
        .get("lineNumber")
        .and_then(Value::as_i64)
        .or_else(|| {
            top_frame
                .and_then(|f| f.get("lineNumber"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0);
    let column_number = result
        .get("columnNumber")
        .and_then(Value::as_i64)
        .or_else(|| {
            top_frame
                .and_then(|f| f.get("columnNumber"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0);
    let script_id = result
        .get("scriptId")
        .and_then(Value::as_str)
        .or_else(|| {
            top_frame
                .and_then(|f| f.get("scriptId"))
                .and_then(Value::as_str)
        })
        .or_else(|| exception.get("scriptId").and_then(Value::as_str))
        .map(str::to_owned);
    let text = result
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("Uncaught");
    let mut details = json!({
        "exceptionId": exception_id,
        "text": text,
        "lineNumber": line_number,
        "columnNumber": column_number,
        "exception": exception
    });
    if let Some(script_id) = script_id {
        details["scriptId"] = json!(script_id);
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert("exceptionDetails".to_string(), details);
    }
}

fn find_frame_url<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    if tree["frame"]["id"].as_str() == Some(id) {
        return tree["frame"]["url"].as_str();
    }
    tree.get("childFrames")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|child| find_frame_url(child, id))
}

fn strip_fragment_and_normalize_root(url: &str) -> String {
    let base = url.split('#').next().unwrap_or(url);
    if let Some(idx) = base.find("://") {
        let rest = &base[idx + 3..];
        if !rest.contains('/') && !rest.contains('?') {
            return format!("{base}/");
        }
    }
    base.to_owned()
}

fn is_same_document_hash_navigation(current_url: &str, requested_url: &str) -> Option<String> {
    if requested_url.starts_with('#') && !current_url.is_empty() {
        let base = current_url.split('#').next().unwrap_or(current_url);
        return Some(format!("{base}{requested_url}"));
    }
    if !current_url.is_empty() && requested_url.contains('#') {
        let cur = strip_fragment_and_normalize_root(current_url);
        let req = strip_fragment_and_normalize_root(requested_url);
        if cur == req {
            return Some(requested_url.to_owned());
        }
    }
    None
}

fn split_url_scheme_and_host(url: &str) -> (Option<&str>, Option<&str>) {
    let Some(idx) = url.find("://") else {
        return (None, None);
    };
    let scheme = &url[..idx];
    let after = &url[idx + 3..];
    let authority = after.split(&['/', '?', '#'][..]).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|h| &host_port[..=h.len()])
    } else {
        host_port.split(':').next()
    };
    (Some(scheme), host.filter(|h| !h.is_empty()))
}

fn webkit_cookie_to_cdp(cookie: &Value) -> Value {
    let mut c = cookie.clone();
    let session = c.get("session").and_then(Value::as_bool) == Some(true);
    let expires = if session {
        json!(-1)
    } else {
        json!(c.get("expires").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0)
    };
    let size = c.get("name").and_then(Value::as_str).unwrap_or("").len()
        + c.get("value").and_then(Value::as_str).unwrap_or("").len();
    if let Some(obj) = c.as_object_mut() {
        obj.insert("expires".to_string(), expires);
        obj.insert("size".to_string(), json!(size));
        obj.insert("priority".to_string(), json!("Medium"));
    }
    c
}

fn cdp_cookie_to_webkit(cookie: &Value) -> Value {
    let url = cookie.get("url").and_then(Value::as_str).unwrap_or("");
    let (scheme, host) = split_url_scheme_and_host(url);
    let expires = cookie.get("expires").and_then(Value::as_f64);
    let session = expires.map_or(true, |e| !e.is_finite() || e < 0.0);
    let expires_ms = if session {
        0.0
    } else {
        expires.unwrap() * 1000.0
    };
    let domain = cookie
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(host)
        .unwrap_or("");
    let path = cookie
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("/");
    let secure = cookie
        .get("secure")
        .and_then(Value::as_bool)
        .unwrap_or(scheme == Some("https"));
    let http_only = cookie
        .get("httpOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let same_site = cookie
        .get("sameSite")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("None");
    json!({
        "name": cookie.get("name").and_then(Value::as_str).unwrap_or(""),
        "value": cookie.get("value").and_then(Value::as_str).unwrap_or(""),
        "domain": domain,
        "path": path,
        "expires": expires_ms,
        "session": session,
        "httpOnly": http_only,
        "secure": secure,
        "sameSite": same_site
    })
}

fn webkit_network_conditions(conditions: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for (webkit_key, cdp_key) in [("bandwidth", "downloadThroughput"), ("latency", "latency")] {
        if let Some(value) = conditions
            .get(cdp_key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            out.insert(webkit_key.to_string(), json!((value.round() as i64).max(1)));
        }
    }
    Value::Object(out)
}

fn find_frame_in_tree(node: &Value, name: &str, url: &str) -> Option<String> {
    fn walk(tree: &Value, name: &str, url: &str, matches: &mut Vec<String>) {
        if let Some(frame) = tree.get("frame").and_then(Value::as_object) {
            let fid = frame.get("id").and_then(Value::as_str);
            let is_child = fid.is_some() && frame.get("parentId").is_some_and(|v| !v.is_null());
            let identified = (!name.is_empty()
                && frame.get("name").and_then(Value::as_str) == Some(name))
                || (name.is_empty()
                    && !url.is_empty()
                    && frame.get("url").and_then(Value::as_str) == Some(url));
            if is_child && identified {
                matches.push(fid.unwrap().to_owned());
            }
        }
        if let Some(children) = tree.get("childFrames").and_then(Value::as_array) {
            for child in children {
                walk(child, name, url, matches);
            }
        }
    }
    let mut matches = Vec::new();
    walk(node, name, url, &mut matches);
    (matches.len() == 1).then(|| matches.remove(0))
}

fn child_frame_at(node: &Value, parent_frame_id: &str, index: usize) -> Option<String> {
    let children = node.get("childFrames").and_then(Value::as_array)?;
    if node["frame"]["id"].as_str() == Some(parent_frame_id) {
        return children
            .get(index)?
            .get("frame")?
            .get("id")?
            .as_str()
            .map(str::to_owned);
    }
    children
        .iter()
        .find_map(|child| child_frame_at(child, parent_frame_id, index))
}

fn context_mapping_failed() -> PageCdpOutput {
    PageCdpOutput::client(
        json!({"method":"Inspector.detached","params":{"reason":"native frame origin for execution context is unavailable"}}),
    )
}

fn rollback_failure(request: &Value, primary: &Value, cleanup: Option<&Value>) -> Value {
    let mut response = reply(request, json!({}));
    response.as_object_mut().unwrap().remove("result");
    response["error"] = primary.clone();
    if let Some(cleanup) = cleanup {
        response["error"]["data"] =
            json!({"primaryData":primary.get("data"),"cleanupError":cleanup});
    }
    response
}
fn memory_metrics(event: &Value) -> Option<Value> {
    let timestamp = event["timestamp"]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)?;
    let categories = event["categories"].as_array()?;
    if categories.is_empty() || categories.len() > 6 {
        return None;
    }
    let mut metrics = vec![json!({"name":"Timestamp", "value":timestamp})];
    for category in categories {
        // WebKit JavaScript includes GCHeap and GCOwned allocations: neither
        // CDP JSHeapUsedSize nor JSHeapTotalSize describes it accurately.
        let name = match category["type"].as_str()? {
            "javascript" => "WebKitJavaScriptMemory",
            "jit" => "WebKitJITMemory",
            "images" => "WebKitImageMemory",
            "layers" => "WebKitLayerMemory",
            "page" => "WebKitPageMemory",
            "other" => "WebKitOtherMemory",
            _ => return None,
        };
        let size = category["size"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)?;
        if metrics.iter().any(|metric| metric["name"] == name) {
            return None;
        }
        metrics.push(json!({"name":name,"value":size}));
    }
    Some(json!(metrics))
}

fn valid_tree(tree: &Value) -> bool {
    fn validate(tree: &Value, depth: usize) -> bool {
        depth <= 64
            && tree.get("frame").is_some_and(|frame| {
                frame["id"].as_str().is_some_and(|id| !id.is_empty()) && frame["url"].is_string()
            })
            && tree.get("childFrames").map_or(true, |frames| {
                frames.as_array().is_some_and(|frames| {
                    frames.len() <= 512 && frames.iter().all(|frame| validate(frame, depth + 1))
                })
            })
    }
    validate(tree, 0)
}
fn tree_contains_frame(tree: &Value, id: &str) -> bool {
    tree["frame"]["id"].as_str() == Some(id)
        || tree
            .get("childFrames")
            .and_then(Value::as_array)
            .is_some_and(|frames| frames.iter().any(|frame| tree_contains_frame(frame, id)))
}
fn clean_frame_tree(tree: &Value) -> Value {
    let mut cleaned = serde_json::Map::new();
    if let Some(frame) = tree.get("frame") {
        cleaned.insert("frame".into(), frame.clone());
    }
    if let Some(child_frames) = tree.get("childFrames").and_then(Value::as_array) {
        let cleaned_children: Vec<Value> = child_frames.iter().map(clean_frame_tree).collect();
        cleaned.insert("childFrames".into(), Value::Array(cleaned_children));
    }
    Value::Object(cleaned)
}
fn alias_root_frame_id(tree: &mut Value, target_id: &str) {
    let old_root_id = tree
        .get("frame")
        .and_then(|f| f.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(frame) = tree.get_mut("frame").and_then(Value::as_object_mut) {
        frame.insert("id".to_string(), json!(target_id));
        frame
            .entry("loaderId".to_string())
            .or_insert_with(|| json!("loader-1"));
        frame
            .entry("mimeType".to_string())
            .or_insert_with(|| json!("text/html"));
    }
    if let (Some(old_id), Some(children)) = (
        old_root_id.as_deref(),
        tree.get_mut("childFrames").and_then(Value::as_array_mut),
    ) {
        for child in children {
            if let Some(cf) = child.get_mut("frame").and_then(Value::as_object_mut) {
                if cf.get("parentId").and_then(Value::as_str) == Some(old_id) {
                    cf.insert("parentId".to_string(), json!(target_id));
                }
                cf.entry("loaderId".to_string())
                    .or_insert_with(|| json!("loader-child"));
                cf.entry("mimeType".to_string())
                    .or_insert_with(|| json!("text/html"));
            }
        }
    }
}
fn screenshot_rect(value: &Value) -> Option<Value> {
    if value
        .get("scale")
        .and_then(Value::as_f64)
        .is_some_and(|scale| scale != 1.0)
    {
        return None;
    }
    let x = value.get("x")?.as_f64()?;
    let y = value.get("y")?.as_f64()?;
    let width = value.get("width")?.as_f64()?;
    let height = value.get("height")?.as_f64()?;
    if ![x, y, width, height]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0 && v.fract() == 0.0)
        || width == 0.0
        || height == 0.0
        || width * height > 4_194_304.0
    {
        return None;
    }
    Some(json!({"x":x,"y":y,"width":width,"height":height,"coordinateSystem":"Page"}))
}
fn header_object(value: Option<&Value>) -> Option<Value> {
    let mut headers = serde_json::Map::new();
    if let Some(value) = value {
        let values = value.as_array()?;
        if values.len() > 128 {
            return None;
        }
        for entry in values {
            let name = entry.get("name")?.as_str()?;
            let value = entry.get("value")?.as_str()?;
            if name.is_empty()
                || name.len() + value.len() > 16 * 1024
                || headers
                    .keys()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(name))
            {
                return None;
            }
            headers.insert(name.to_owned(), json!(value));
        }
    }
    Some(Value::Object(headers))
}

fn valid_png(bytes: &[u8]) -> bool {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: MAX_SCREENSHOT_BYTES,
    });
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let info = reader.info();
    if info.width == 0 || info.height == 0 || reader.output_buffer_size() > MAX_SCREENSHOT_BYTES {
        return false;
    }
    let mut pixels = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut pixels).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_context_queries_ignore_errors_missing_results_and_expiry() {
        for retire in [
            "Page.frameDetached",
            "Runtime.executionContextsCleared",
            "Page.frameNavigated",
        ] {
            for outcome in ["error", "missing", "expiry"] {
                let mut adapter = adapter();
                let lookup = adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":41,"type":"normal","name":"","frameId":"old"}}}));
                let id = lookup.wire[0]["id"].as_i64().unwrap();
                adapter.incoming(json!({"method":retire,"params":{"frameId":"old","frame":{"id":"old","url":"https://new.test","securityOrigin":"https://new.test"}}}));
                let output =
                    match outcome {
                        "expiry" => {
                            adapter.pending.get_mut(&id).unwrap().deadline = Instant::now();
                            adapter.expired()
                        }
                        "error" => adapter
                            .incoming(
                                json!({"id":id,"error":{"code":-32000,"message":"old failure"}}),
                            )
                            .client,
                        _ => adapter.incoming(json!({"id":id})).client,
                    };
                assert!(
                    output.is_empty(),
                    "{retire}/{outcome} must not detach a replacement realm"
                );
                assert!(adapter.is_usable());
            }
        }
    }

    #[test]
    fn stale_trees_retry_with_original_deadline_without_overwriting_new_origins() {
        for method in ["context", "Page.getFrameTree", "Page.navigate"] {
            let mut adapter = adapter();
            let lookup = if method == "context" {
                adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":41,"type":"normal","name":"","frameId":"main"}}}))
            } else {
                adapter
                    .outgoing(json!({"id":7,"method":method,"params":{"url":"https://next.test"}}))
            };
            let id = lookup.wire[0]["id"].as_i64().unwrap();
            let deadline = adapter.pending[&id].deadline;
            adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"child","parentId":"main","url":"https://c.test","securityOrigin":"https://c.test"}}}));
            let new_realm = adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":42,"type":"normal","name":"","frameId":"child"}}}));
            assert_eq!(
                new_realm.client[0]["params"]["context"]["origin"],
                "https://c.test"
            );
            let retried = adapter.incoming(json!({"id":id,"result":{"frameTree":{"frame":{"id":"main","securityOrigin":"https://a.test"},"childFrames":[{"frame":{"id":"child","securityOrigin":"https://b.test"}}]}}}));
            assert!(retried.client.is_empty());
            assert_eq!(retried.wire[0]["method"], "Page.getResourceTree");
            assert_eq!(
                adapter.pending[&retried.wire[0]["id"].as_i64().unwrap()].deadline,
                deadline
            );
            assert_eq!(adapter.frame_origins["child"], "https://c.test");
        }
    }

    #[test]
    fn native_worlds_have_independent_identity_evaluation_and_retirement() {
        let mut adapter = adapter();
        adapter.remember_frame_origins(
            &json!({"frame":{"id":"child","securityOrigin":"https://child.test"}}),
        );
        for (id, kind, is_default) in [
            (41, "normal", true),
            (42, "user", false),
            (43, "internal", false),
        ] {
            let output = adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":id,"type":kind,"name":kind,"frameId":"child"}}}));
            let mapped = &output.client[0]["params"]["context"];
            assert_eq!(mapped["origin"], "https://child.test");
            assert_eq!(mapped["auxData"]["isDefault"], is_default);
            assert_eq!(
                mapped["auxData"]["type"],
                if is_default { "default" } else { "isolated" }
            );
            let evaluate = adapter.outgoing(json!({"id":id,"method":"Runtime.evaluate","params":{"expression":"6*7","contextId":id}}));
            assert_eq!(evaluate.wire[0]["params"]["contextId"], id);
            assert!(evaluate.wire[0]["params"]
                .get("executionContextId")
                .is_none());
        }
        let invalid = adapter.outgoing(json!({"id":90,"method":"Runtime.evaluate","params":{"expression":"6*7","executionContextId":42}}));
        assert!(invalid.wire.is_empty());
        assert_eq!(invalid.client[0]["error"]["code"], -32602);
        assert_eq!(adapter.frame_contexts["child"], 41);
        let commit = adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"child","parentId":"main","url":"https://next.test","securityOrigin":"https://next.test"}}}));
        let destroyed: Vec<_> = commit
            .client
            .iter()
            .filter(|message| message["method"] == "Runtime.executionContextDestroyed")
            .map(|message| message["params"]["executionContextId"].as_i64().unwrap())
            .collect();
        assert_eq!(destroyed, vec![41, 42, 43]);
        for id in [41, 42, 43] {
            let evaluate = adapter.outgoing(json!({"id":100 + id,"method":"Runtime.evaluate","params":{"expression":"6*7","contextId":id}}));
            assert!(evaluate.wire.is_empty());
            assert_eq!(evaluate.client[0]["error"]["code"], -32602);
        }
        assert!(adapter.frame_contexts.is_empty());
    }

    #[test]
    fn late_world_tree_reply_cannot_revive_retired_or_reused_context() {
        let mut adapter = adapter();
        let lookup = adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":42,"type":"user","name":"old","frameId":"child"}}}));
        adapter.incoming(json!({"method":"Runtime.executionContextDestroyed","params":{"executionContextId":42}}));
        let replacement = adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":42,"type":"internal","name":"new","frameId":"child"}}}));
        let old = adapter.incoming(json!({"id":lookup.wire[0]["id"],"result":{"frameTree":{"frame":{"id":"child","url":"https://stale.test/","securityOrigin":"https://stale.test"}}}}));
        assert!(old.client.is_empty() && old.wire.is_empty());
        let new = adapter.incoming(json!({"id":replacement.wire[0]["id"],"result":{"frameTree":{"frame":{"id":"child","url":"https://new.test/","securityOrigin":"https://new.test"}}}}));
        assert_eq!(new.client[0]["params"]["context"]["name"], "new");
        assert_eq!(
            new.client[0]["params"]["context"]["origin"],
            "https://new.test"
        );
    }

    #[test]
    fn console_object_id_proves_live_world_and_preserves_ambiguous_messages() {
        let mut adapter = adapter();
        adapter.remember_frame_origins(
            &json!({"frame":{"id":"child","securityOrigin":"https://child.test"}}),
        );
        for (id, kind) in [(41, "normal"), (42, "user")] {
            adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":id,"type":kind,"name":"","frameId":"child"}}}));
        }
        let event = json!({"method":"Console.messageAdded","params":{"message":{
            "source":"console-api","type":"log","level":"log","text":"value","timestamp":12.5,
            "parameters":[{"type":"string","value":"value"},{"type":"object","objectId":"{\"injectedScriptId\":42,\"id\":7}"}]
        }}});
        let output = adapter.incoming(event.clone());
        assert_eq!(output.client[0], event);
        assert_eq!(output.client[1]["method"], "Runtime.consoleAPICalled");
        assert_eq!(output.client[1]["params"]["executionContextId"], 42);
        assert_eq!(output.client[1]["params"]["timestamp"], 12500.0);
        assert_eq!(
            output.client[1]["params"]["args"],
            event["params"]["message"]["parameters"]
        );
        for level in ["log", "info", "warning", "error", "debug"] {
            let mut native = event.clone();
            native["params"]["message"]["level"] = json!(level);
            assert_eq!(adapter.incoming(native).client[1]["params"]["type"], level);
        }
        for params in [
            json!([{"type":"string","value":"no object"}]),
            json!([{"type":"object","objectId":"invalid"}]),
            json!([{"type":"object","objectId":"{\"injectedScriptId\":42,\"id\":7}"},{"type":"object","objectId":"{\"injectedScriptId\":41,\"id\":8}"}]),
            json!([{"type":"object","objectId":"{\"injectedScriptId\":999,\"id\":7}"}]),
        ] {
            let mut invalid = event.clone();
            invalid["params"]["message"]["parameters"] = params;
            assert_eq!(adapter.incoming(invalid.clone()).client, vec![invalid]);
        }
        let mut no_time = event.clone();
        no_time["params"]["message"]
            .as_object_mut()
            .unwrap()
            .remove("timestamp");
        assert_eq!(adapter.incoming(no_time.clone()).client, vec![no_time]);
        adapter.incoming(json!({"method":"Runtime.executionContextDestroyed","params":{"executionContextId":42}}));
        assert_eq!(adapter.incoming(event.clone()).client, vec![event.clone()]);
        adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":42,"type":"user","name":"replacement","frameId":"child"}}}));
        assert_eq!(adapter.incoming(event.clone()).client, vec![event]);
    }

    #[test]
    fn page_context_fields_come_from_native_id_world_and_frame_origin() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let created = json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":41,"type":"normal","name":"","frameId":"cross"}}});
        let lookup = adapter.incoming(created.clone());
        assert_eq!(lookup.wire[0]["method"], "Page.getResourceTree");
        assert!(lookup.client.is_empty());
        let mapped=adapter.incoming(json!({"id":lookup.wire[0]["id"],"result":{"frameTree":{
            "frame":{"id":"main","url":"https://a.test/","securityOrigin":"https://a.test"},
            "childFrames":[{"frame":{"id":"cross","parentId":"main","url":"https://b.test/","securityOrigin":"https://b.test"}}]
        }}}));
        assert_eq!(
            mapped.client[0]["params"]["context"]["origin"],
            "https://b.test"
        );
        assert_eq!(
            mapped.client[0]["params"]["context"]["auxData"]["frameId"],
            "cross"
        );
        assert_eq!(mapped.client[0]["params"]["context"]["id"], 41);
        assert_eq!(
            mapped.client[0]["params"]["context"]["uniqueId"],
            "cross.41"
        );
        let navigated=adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"cross","parentId":"main","url":"https://c.test/new","securityOrigin":"https://c.test"}}}));
        assert_eq!(
            navigated.client[0]["method"],
            "Runtime.executionContextDestroyed"
        );
        let recreated=adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":42,"type":"normal","name":"","frameId":"cross"}}}));
        assert_eq!(
            recreated.client[0]["params"]["context"]["origin"],
            "https://c.test"
        );
        assert_eq!(recreated.client[0]["params"]["context"]["id"], 42);
    }

    #[test]
    fn late_context_origin_reply_cannot_announce_a_retired_frame_realm() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let lookup=adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":41,"type":"normal","name":"","frameId":"old"}}}));
        adapter.incoming(json!({"method":"Page.frameDetached","params":{"frameId":"old"}}));
        let late=adapter.incoming(json!({"id":lookup.wire[0]["id"],"result":{"frameTree":{"frame":{"id":"old","url":"https://a.test","securityOrigin":"https://a.test"}}}}));
        assert!(late.client.is_empty());
        assert!(adapter.announced_contexts.is_empty());
    }

    #[test]
    fn missing_context_origin_closes_local_mapping_and_never_sends_an_unknown_rpc_id() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let lookup=adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":41,"type":"normal","name":"","frameId":"child"}}}));
        let failed = adapter.incoming(
            json!({"id":lookup.wire[0]["id"],"error":{"code":-32601,"message":"no frame tree"}}),
        );
        assert_eq!(failed.client[0]["method"], "Inspector.detached");
        assert!(!adapter.is_usable());
        assert!(failed.client[0].get("id").is_none());
        let next = adapter
            .outgoing(json!({"id":12,"method":"Runtime.evaluate","params":{"expression":"6*7"}}));
        assert!(next.wire.is_empty());
        assert_eq!(next.client[0]["error"]["code"], -32000);
    }

    #[test]
    fn main_navigation_retires_announced_child_realms_before_frame_commit() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        adapter.remember_frame_origins(&json!({"frame":{"id":"main","securityOrigin":"https://a.test"},"childFrames":[{"frame":{"id":"child","securityOrigin":"https://b.test"}}]}));
        for (id, frame) in [(1, "main"), (2, "child")] {
            let announced=adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{"context":{"id":id,"type":"normal","name":"","frameId":frame}}}));
            assert_eq!(announced.client[0]["params"]["context"]["id"], id);
        }
        let commit=adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"main","url":"https://c.test","securityOrigin":"https://c.test"}}}));
        let mut destroyed = commit
            .client
            .iter()
            .filter(|m| m["method"] == "Runtime.executionContextDestroyed")
            .map(|m| m["params"]["executionContextId"].as_i64().unwrap())
            .collect::<Vec<_>>();
        destroyed.sort();
        assert_eq!(destroyed, vec![1, 2]);
        assert_eq!(
            commit.client.last().unwrap()["method"],
            "Page.frameNavigated"
        );
        assert!(adapter.frame_contexts.is_empty());
        assert!(!adapter.frame_origins.contains_key("child"));
    }

    #[test]
    fn fetch_override_response_and_disable_remove_real_native_interception() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let add = adapter.outgoing(json!({"id":1,"method":"Fetch.enable","params":{"patterns":[{"requestStage":"Response"}]}}));
        let enabled = adapter.incoming(json!({"id":add.wire[0]["id"],"result":{}}));
        adapter.incoming(json!({"method":"Network.requestWillBeSent","params":{"requestId":"native","frameId":"frame","request":{"url":"https://a.test"}}}));
        let paused = adapter.incoming(json!({"method":"Network.responseIntercepted","params":{"requestId":"native","response":{"status":200,"headers":{}}}}));
        assert_eq!(
            paused.client[0]["method"], "Fetch.requestPaused",
            "native may pause before enable ACK"
        );
        adapter.incoming(json!({"id":enabled.wire[0]["id"],"result":{}}));
        let fulfilled = adapter.outgoing(json!({"id":2,"method":"Fetch.fulfillRequest","params":{"requestId":"native","responseCode":201,"body":"b2s="}}));
        assert_eq!(fulfilled.wire[0]["method"], "Network.interceptWithResponse");
        assert_eq!(fulfilled.wire[0]["params"]["content"], "b2s=");
        adapter.incoming(json!({"id":fulfilled.wire[0]["id"],"result":{}}));
        let disable = adapter.outgoing(json!({"id":3,"method":"Fetch.disable"}));
        let remove = adapter.incoming(json!({"id":disable.wire[0]["id"],"result":{}}));
        assert_eq!(remove.wire[0]["method"], "Network.removeInterception");
        assert_eq!(
            remove.wire[0]["params"],
            json!({"url":".*","stage":"response","isRegex":true})
        );
        adapter.incoming(json!({"id":remove.wire[0]["id"],"result":{}}));
        let add = adapter.outgoing(json!({"id":4,"method":"Fetch.enable"}));
        assert_eq!(add.wire[0]["method"], "Network.addInterception");
    }

    #[test]
    fn performance_metrics_use_device_seconds_and_named_webkit_bytes_and_stop_sampling() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let early = adapter.outgoing(json!({"id":1,"method":"Performance.getMetrics"}));
        assert_eq!(early.client[0]["error"]["code"], -32000);
        let enabled = adapter.outgoing(json!({"id":2,"method":"Performance.enable"}));
        assert_eq!(enabled.wire[0]["method"], "Memory.enable");
        let start = adapter.incoming(json!({"id":enabled.wire[0]["id"],"result":{}}));
        assert_eq!(start.wire[0]["method"], "Memory.startTracking");
        adapter.incoming(json!({"id":start.wire[0]["id"],"result":{}}));
        let sample = adapter.incoming(json!({"method":"Memory.trackingUpdate","params":{"event":{
            "timestamp":12.5,"categories":[{"type":"javascript","size":4096},{"type":"images","size":1024}]
        }}}));
        assert_eq!(sample.client[0]["method"], "Performance.metrics");
        let metrics = adapter.outgoing(json!({"id":3,"method":"Performance.getMetrics"}));
        assert_eq!(
            metrics.client[0]["result"]["metrics"],
            json!([
                {"name":"Timestamp","value":12.5},{"name":"WebKitJavaScriptMemory","value":4096.0},
                {"name":"WebKitImageMemory","value":1024.0}
            ])
        );
        assert!(
            memory_metrics(&json!({"timestamp":1,"categories":[{"type":"unknown","size":0}]}))
                .is_none()
        );
        let stop = adapter.outgoing(json!({"id":4,"method":"Performance.disable"}));
        assert_eq!(stop.wire[0]["method"], "Memory.stopTracking");
        let disable = adapter.incoming(json!({"id":stop.wire[0]["id"],"result":{}}));
        assert_eq!(disable.wire[0]["method"], "Memory.disable");
        adapter.incoming(json!({"id":disable.wire[0]["id"],"result":{}}));
        assert!(adapter
            .outgoing(json!({"id":5,"method":"Performance.getMetrics"}))
            .client[0]
            .get("error")
            .is_some());
        let gc = adapter.outgoing(json!({"id":6,"method":"HeapProfiler.collectGarbage"}));
        assert_eq!(gc.wire[0]["method"], "Heap.gc");
    }

    #[test]
    fn performance_start_failure_disables_native_domain_and_preserves_primary_error() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let enabled = adapter.outgoing(json!({"id":1,"method":"Performance.enable"}));
        let start = adapter.incoming(json!({"id":enabled.wire[0]["id"],"result":{}}));
        let original = json!({"code":-32000,"message":"native sampling unavailable"});
        let rollback = adapter.incoming(json!({"id":start.wire[0]["id"],"error":original}));
        assert_eq!(rollback.wire[0]["method"], "Memory.disable");
        let output = adapter.incoming(json!({"id":rollback.wire[0]["id"],"result":{}}));
        assert_eq!(output.client[0]["error"], original);
        assert!(!adapter.performance_enabled);
    }

    #[test]
    fn rollback_timeout_retains_primary_and_cleanup_observations() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        let enable = adapter.outgoing(json!({"id":1,"method":"Performance.enable"}));
        let start = adapter.incoming(json!({"id":enable.wire[0]["id"],"result":{}}));
        let rollback=adapter.incoming(json!({"id":start.wire[0]["id"],"error":{"code":-123,"message":"original sampling error","data":{"native":1}}}));
        adapter
            .pending
            .get_mut(&rollback.wire[0]["id"].as_i64().unwrap())
            .unwrap()
            .deadline = Instant::now();
        let result = adapter.expired();
        assert_eq!(result[0]["error"]["code"], -123);
        assert_eq!(result[0]["error"]["data"]["primaryData"]["native"], 1);
        assert_eq!(result[0]["error"]["data"]["cleanupError"]["code"], -32000);
    }

    #[test]
    fn subframe_navigation_selects_native_normal_context_and_detach_removes_it() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(1));
        adapter.incoming(json!({"method":"Runtime.executionContextCreated","params":{
            "context":{"id":101,"type":"normal","frameId":"child","name":""}
        }}));
        let tree = json!({"frame":{"id":"main","url":"https://a.test"},"childFrames":[
            {"frame":{"id":"child","parentId":"main","url":"https://b.test"}}
        ]});
        let request = adapter.outgoing(json!({"id":1,"method":"Page.navigate","params":{"url":"https://b.test/new","frameId":"child"}}));
        let sent =
            adapter.incoming(json!({"id":request.wire[0]["id"],"result":{"frameTree":tree}}));
        assert_eq!(sent.wire[0]["method"], "Runtime.evaluate");
        assert_eq!(sent.wire[0]["params"]["contextId"], 101);
        let evaluated = adapter
            .incoming(json!({"id":sent.wire[0]["id"],"result":{"result":{"type":"undefined"}}}));
        assert!(evaluated.client.is_empty());
        let wrong = adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"main","url":"https://b.test/new"}}}));
        assert!(wrong.client.iter().all(|m| m.get("id").is_none()));
        let committed = adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"child","parentId":"main","url":"https://b.test/new"}}}));
        assert_eq!(committed.client[0]["result"]["frameId"], "child");
        adapter.incoming(json!({"method":"Page.frameDetached","params":{"frameId":"child"}}));
        assert!(!adapter.frame_contexts.contains_key("child"));
    }
    fn adapter() -> PageCdpAdapter {
        PageCdpAdapter::new(Duration::from_secs(5))
    }
    fn tree() -> Value {
        json!({"frame":{"id":"device-top-31","loaderId":"loader-old","url":"https://host.test/"},
        "childFrames":[{"frame":{"id":"device-same-8","parentId":"device-top-31","loaderId":"same-loader","url":"https://host.test/sub"}},
            {"frame":{"id":"device-cross-72","parentId":"device-top-31","loaderId":"cross-loader","url":"https://another.test/"}}]})
    }
    #[test]
    fn review_regression_subframe_navigation_cannot_write_to_main_frame() {
        let mut adapter = adapter();
        for option in ["referrer", "transitionType"] {
            let mut params = json!({"url":"https://host.test/new"});
            params[option] = json!("ignored-before-review");
            let rejected =
                adapter.outgoing(json!({"id":1,"method":"Page.navigate","params":params}));
            assert!(rejected.wire.is_empty());
            assert_eq!(rejected.client[0]["error"]["code"], -32602);
        }
        let sent = adapter.outgoing(json!({"id":2,"method":"Page.navigate","params":{"url":"https://host.test/new","frameId":"child"}}));
        let rejected = adapter.incoming(json!({"id":sent.wire[0]["id"],"result":{"frameTree":{"frame":{"id":"main","url":"https://host.test/"},"childFrames":[{"frame":{"id":"child","url":"https://other.test/"}}]}}}));
        assert!(
            rejected.wire.is_empty(),
            "must not evaluate in the default main context"
        );
        assert_eq!(rejected.client[0]["error"]["code"], -32601);
    }

    #[test]
    fn frame_tree_preserves_native_iframe_ids_and_navigate_waits_for_commit() {
        let mut adapter = adapter();
        let sent = adapter.outgoing(json!({"id":7,"method":"Page.getFrameTree"}));
        assert!(sent.client.is_empty());
        assert_eq!(sent.wire[0]["method"], "Page.getResourceTree");
        let response =
            adapter.incoming(json!({"id":sent.wire[0]["id"],"result":{"frameTree":tree()}}));
        let mut expected_tree = tree();
        prefix_loader_ids_in_tree(&mut expected_tree);
        assert_eq!(response.client[0]["result"]["frameTree"], expected_tree);
        let sent = adapter.outgoing(
            json!({"id":8,"method":"Page.navigate","params":{"url":"https://host.test/new"}}),
        );
        let evaluate =
            adapter.incoming(json!({"id":sent.wire[0]["id"],"result":{"frameTree":tree()}}));
        assert_eq!(evaluate.wire[0]["method"], "Runtime.evaluate");
        assert!(evaluate.client.is_empty());
        let accepted = adapter.incoming(json!({"id":evaluate.wire[0]["id"],"result":{}}));
        assert!(
            accepted.client.is_empty(),
            "expression acknowledgement is not a navigation commit"
        );
        let unrelated=adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"device-cross-72","url":"https://host.test/new"}}}));
        assert_eq!(unrelated.client.len(), 1);
        assert!(unrelated.client[0].get("id").is_none());
        let committed=adapter.incoming(json!({"method":"Page.frameNavigated","params":{"frame":{"id":"device-top-31","loaderId":"loader-new","url":"https://host.test/new"}}}));
        assert_eq!(committed.client[0]["id"], 8);
        assert_eq!(
            committed.client[0]["result"],
            json!({"frameId":"device-top-31","loaderId":"loader-new"})
        );
        assert_eq!(committed.client[1]["method"], "Page.frameNavigated");
    }
    #[test]
    fn screenshot_uses_real_viewport_then_real_png_and_refuses_jpeg() {
        let mut adapter = adapter();
        assert_eq!(
            adapter
                .outgoing(
                    json!({"id":1,"method":"Page.captureScreenshot","params":{"format":"jpeg"}})
                )
                .client[0]["error"]["code"],
            -32602
        );
        let viewport = adapter.outgoing(json!({"id":2,"method":"Page.captureScreenshot"}));
        assert!(viewport.client.is_empty());
        assert_eq!(viewport.wire[0]["method"], "Runtime.evaluate");
        let capture=adapter.incoming(json!({"id":viewport.wire[0]["id"],"result":{"result":{"type":"object","value":{"x":2,"y":3,"width":20,"height":30}}}}));
        assert_eq!(capture.wire[0]["method"], "Page.snapshotRect");
        assert_eq!(capture.wire[0]["params"]["width"], 20.0);
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 2, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[255, 0, 0, 0, 255, 0])
                .unwrap();
        }
        let png = STANDARD.encode(encoded);
        let response=adapter.incoming(json!({"id":capture.wire[0]["id"],"result":{"dataURL":format!("data:image/png;base64,{png}")}}));
        assert_eq!(response.client[0], json!({"id":2,"result":{"data":png}}));
        let send=adapter.outgoing(json!({"id":3,"method":"Page.captureScreenshot","params":{"clip":{"x":0,"y":0,"width":2,"height":2,"scale":1}}}));
        let failure = adapter.incoming(
            json!({"id":send.wire[0]["id"],"result":{"dataURL":"data:image/jpeg;base64,ZmFrZQ=="}}),
        );
        assert!(failure.client[0].get("error").is_some());
    }
    #[test]
    fn fetch_requires_device_acknowledgements_and_real_paused_request_ids() {
        let mut adapter = adapter();
        let add = adapter.outgoing(json!({"id":1,"method":"Fetch.enable"}));
        assert!(add.client.is_empty());
        assert_eq!(add.wire[0]["method"], "Network.addInterception");
        let enable = adapter.incoming(json!({"id":add.wire[0]["id"],"result":{}}));
        assert!(enable.client.is_empty());
        assert_eq!(enable.wire[0]["method"], "Network.setInterceptionEnabled");
        assert_eq!(
            adapter
                .incoming(json!({"id":enable.wire[0]["id"],"result":{}}))
                .client[0]["id"],
            1
        );
        assert!(adapter.outgoing(json!({"id":2,"method":"Fetch.continueRequest","params":{"requestId":"never-existed"}})).client[0].get("error").is_some());
        adapter.incoming(json!({"method":"Network.requestWillBeSent","params":{"requestId":"native-request-89","frameId":"device-cross-72","type":"Document","request":{"url":"https://another.test/","method":"GET","headers":{}}}}));
        let paused=adapter.incoming(json!({"method":"Network.requestIntercepted","params":{"requestId":"native-request-89","request":{"url":"https://another.test/","method":"GET","headers":{}}}}));
        assert_eq!(paused.client[0]["method"], "Fetch.requestPaused");
        assert_eq!(paused.client[0]["params"]["frameId"], "device-cross-72");
        let resume=adapter.outgoing(json!({"id":3,"method":"Fetch.continueRequest","params":{"requestId":"native-request-89"}}));
        assert!(resume.client.is_empty());
        assert_eq!(resume.wire[0]["method"], "Network.interceptContinue");
        let failed=adapter.incoming(json!({"id":resume.wire[0]["id"],"error":{"code":-32001,"message":"device rejected request"}}));
        assert_eq!(
            failed.client[0],
            json!({"id":3,"error":{"code":-32001,"message":"device rejected request"}})
        );
        assert!(adapter.paused.contains_key("native-request-89"));
        let retry=adapter.outgoing(json!({"id":4,"method":"Fetch.continueRequest","params":{"requestId":"native-request-89"}}));
        adapter.incoming(json!({"id":retry.wire[0]["id"],"result":{}}));
        assert!(!adapter.paused.contains_key("native-request-89"));
    }
    #[test]
    fn unsupported_input_metrics_and_expired_commands_cannot_succeed() {
        let mut adapter = adapter();
        for method in [
            "Input.synthesizePinchGesture",
            "Input.imeSetComposition",
            "Memory.getDOMCounters",
        ] {
            assert_eq!(
                adapter.outgoing(json!({"id":1,"method":method})).client[0]["error"]["code"],
                -32601
            );
        }
        for method in [
            "Input.dispatchMouseEvent",
            "Input.dispatchKeyEvent",
            "Input.insertText",
            "Input.dispatchTouchEvent",
        ] {
            assert_eq!(
                adapter.outgoing(json!({"id":2,"method":method})).client[0]["error"]["code"],
                -32602
            );
        }
        let mouse = adapter.outgoing(json!({
            "id": 3,
            "method": "Input.dispatchMouseEvent",
            "params": {"type": "mousePressed", "x": 10, "y": 20, "button": "left", "clickCount": 1}
        }));
        assert_eq!(mouse.wire[0]["method"], "Runtime.evaluate");
        assert!(mouse.wire[0]["params"]["expression"]
            .as_str()
            .unwrap()
            .starts_with("/*cdp-input:mouse*/"));
        let mouse_done = adapter.incoming(json!({
            "id": mouse.wire[0]["id"],
            "result": {"result": {"type": "boolean", "value": true}}
        }));
        assert_eq!(mouse_done.client[0], json!({"id": 3, "result": {}}));
        let sent = adapter.outgoing(json!({"id":9,"method":"Page.enable"}));
        adapter
            .pending
            .get_mut(&sent.wire[0]["id"].as_i64().unwrap())
            .unwrap()
            .deadline = Instant::now();
        assert_eq!(adapter.expired()[0]["id"], 9);
        assert!(
            adapter
                .incoming(json!({"id":sent.wire[0]["id"],"result":{}}))
                .client
                .is_empty(),
            "late responses cannot turn timeouts into success"
        );
    }

    #[test]
    fn page_reload_and_console_message_translation() {
        let mut adapter = adapter();
        let reload = adapter
            .outgoing(json!({"id": 10, "method": "Page.reload", "params": {"ignoreCache": true}}));
        assert_eq!(reload.wire[0]["method"], "Page.reload");
        assert_eq!(reload.wire[0]["params"]["ignoreCache"], true);

        let console_msg = json!({
            "method": "Console.messageAdded",
            "params": {
                "message": {
                    "source": "console-api",
                    "level": "error",
                    "text": "test console error message"
                }
            }
        });
        let output = adapter.incoming(console_msg.clone());
        assert_eq!(output.client, vec![console_msg], "native console evidence must be preserved without fabricating a Runtime context or timestamp");

        // When the main frame and its default (`normal`) context are active, primitive-only
        // console.log/info/warn/error/debug synthesizes Runtime.consoleAPICalled to that context.
        let created = adapter.incoming(json!({
            "method": "Runtime.executionContextCreated",
            "params": {"context": {"id": 31, "type": "normal", "name": "", "frameId": "main"}}
        }));
        let announced = adapter.incoming(json!({
            "id": created.wire[0]["id"],
            "result": {"frameTree": {"frame": {"id": "main", "url": "https://a.test/", "securityOrigin": "https://a.test"}}}
        }));
        assert_eq!(
            announced.client[0]["method"],
            "Runtime.executionContextCreated"
        );
        let prim_console = json!({
            "method": "Console.messageAdded",
            "params": {
                "message": {
                    "source": "console-api",
                    "type": "log",
                    "level": "info",
                    "text": "primitive-info",
                    "timestamp": 25.0,
                    "parameters": [
                        {"type": "string", "value": "primitive-info"},
                        {"type": "number", "value": 7}
                    ]
                }
            }
        });
        let prim_out = adapter.incoming(prim_console.clone());
        assert_eq!(prim_out.client[0], prim_console);
        assert_eq!(prim_out.client[1]["method"], "Runtime.consoleAPICalled");
        assert_eq!(prim_out.client[1]["params"]["type"], "info");
        assert_eq!(prim_out.client[1]["params"]["executionContextId"], 31);
        assert_eq!(prim_out.client[1]["params"]["timestamp"], 25_000.0);

        let download_invalid =
            adapter.outgoing(json!({"id": 11, "method": "Page.setDownloadBehavior"}));
        assert_eq!(download_invalid.client[0]["error"]["code"], -32602);
        let download_ok = adapter.outgoing(json!({
            "id": 12,
            "method": "Page.setDownloadBehavior",
            "params": {"behavior": "allow", "downloadPath": "C:/tmp"}
        }));
        assert_eq!(download_ok.client[0], json!({"id": 12, "result": {}}));
        assert_eq!(
            adapter.download_behavior().map(|p| p.behavior.as_str()),
            Some("allow")
        );
    }

    #[test]
    fn runtime_enable_enqueues_console_enable_and_announces_contexts_with_unique_id_before_reply() {
        let mut adapter = PageCdpAdapter::with_target_id(Duration::from_secs(1), "target-1");
        adapter.alias_main_frame_to_target = true;
        adapter.remember_frame_origins(
            &json!({"frame":{"id":"main","securityOrigin":"https://app.test"}}),
        );
        adapter.frame_id = Some("main".into());
        // Context created prior to a Runtime.disable -> Runtime.enable cycle.
        let created = adapter.incoming(json!({
            "method": "Runtime.executionContextCreated",
            "params": {"context": {"id": 7, "type": "normal", "name": "", "frameId": "main"}}
        }));
        assert_eq!(
            created.client[0]["params"]["context"]["uniqueId"],
            "target-1.7"
        );
        assert_eq!(
            created.client[0]["params"]["context"]["auxData"]["frameId"],
            "target-1"
        );

        let _ = adapter.outgoing(json!({"id": 1, "method": "Runtime.disable"}));
        let enable = adapter.outgoing(json!({"id": 2, "method": "Runtime.enable"}));
        assert_eq!(enable.wire.len(), 1);
        assert_eq!(enable.wire[0]["method"], "Runtime.enable");

        let ack = adapter.incoming(json!({"id": 2, "result": {}}));
        assert!(ack.wire.iter().any(|m| m["method"] == "Console.enable"));
        assert_eq!(ack.client.len(), 2);
        assert_eq!(ack.client[0]["method"], "Runtime.executionContextCreated");
        assert_eq!(ack.client[0]["params"]["context"]["uniqueId"], "target-1.7");
        assert_eq!(ack.client[1]["id"], 2);
        assert_eq!(ack.client[1]["result"], json!({}));

        // Log.enable also enqueues Console.enable when not yet enabled.
        let mut log_adapter = self::adapter();
        let log_enable = log_adapter.outgoing(json!({"id": 3, "method": "Log.enable"}));
        assert_eq!(log_enable.client[0], json!({"id": 3, "result": {}}));
        assert!(log_enable
            .wire
            .iter()
            .any(|m| m["method"] == "Console.enable"));
    }

    #[test]
    fn runtime_evaluate_await_promise_exception_details_side_effect_and_get_properties() {
        let mut adapter = adapter();
        // Completion throwOnSideEffect is permitted and stripped; eager preview is rejected.
        let eager = adapter.outgoing(json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {"expression": "foo()", "throwOnSideEffect": true}
        }));
        assert!(eager.wire.is_empty());
        assert_eq!(eager.client[0]["error"]["code"], -32601);

        let completion = adapter.outgoing(json!({
            "id": 2,
            "method": "Runtime.evaluate",
            "params": {"expression": "win", "throwOnSideEffect": true, "objectGroup": "completion"}
        }));
        assert_eq!(completion.wire[0]["method"], "Runtime.evaluate");
        assert!(completion.wire[0]["params"]
            .get("throwOnSideEffect")
            .is_none());
        let thrown = adapter.incoming(json!({
            "id": completion.wire[0]["id"],
            "result": {
                "wasThrown": true,
                "lineNumber": 4,
                "columnNumber": 9,
                "scriptId": "17",
                "result": {"type": "object", "className": "TypeError", "description": "TypeError: boom"}
            }
        }));
        let details = &thrown.client[0]["result"]["exceptionDetails"];
        assert_eq!(details["text"], "Uncaught");
        assert_eq!(details["lineNumber"], 4);
        assert_eq!(details["columnNumber"], 9);
        assert_eq!(details["scriptId"], "17");
        assert!(details["exceptionId"].as_i64().unwrap() >= 1);
        assert_eq!(details["exception"]["subtype"], "error");

        // awaitPromise chains Runtime.callFunctionOn with async function() { return await this; }.
        let eval = adapter.outgoing(json!({
            "id": 3,
            "method": "Runtime.evaluate",
            "params": {"expression": "Promise.resolve(42)", "awaitPromise": true, "returnByValue": true}
        }));
        assert!(eval.wire[0]["params"].get("awaitPromise").is_none());
        assert!(eval.wire[0]["params"].get("returnByValue").is_none());
        let chained = adapter.incoming(json!({
            "id": eval.wire[0]["id"],
            "result": {"result": {"type": "object", "className": "Promise", "objectId": "{\"injectedScriptId\":1,\"id\":2}"}}
        }));
        assert_eq!(chained.wire[0]["method"], "Runtime.callFunctionOn");
        assert_eq!(
            chained.wire[0]["params"]["functionDeclaration"],
            "async function() { return await this; }"
        );
        assert_eq!(chained.wire[0]["params"]["awaitPromise"], true);
        assert_eq!(chained.wire[0]["params"]["returnByValue"], true);
        let settled = adapter.incoming(json!({
            "id": chained.wire[0]["id"],
            "result": {"result": {"type": "number", "value": 42}}
        }));
        assert_eq!(settled.client[0]["id"], 3);
        assert_eq!(settled.client[0]["result"]["result"]["value"], 42);

        // Runtime.getProperties normalizes `properties` -> `result` and filters.
        let props_req = adapter.outgoing(json!({
            "id": 4,
            "method": "Runtime.getProperties",
            "params": {"objectId": "obj-1", "accessorPropertiesOnly": false, "nonIndexedPropertiesOnly": true}
        }));
        let props_res = adapter.incoming(json!({
            "id": props_req.wire[0]["id"],
            "result": {
                "properties": [
                    {"name": "0", "value": {"type": "string", "value": "a"}},
                    {"name": "foo", "value": {"type": "number", "value": 1}}
                ]
            }
        }));
        assert_eq!(
            props_res.client[0]["result"]["result"],
            json!([{"name": "foo", "value": {"type": "number", "value": 1}, "configurable": false, "enumerable": false}])
        );
    }

    #[test]
    fn bootstrap_script_bindings_isolated_world_and_process_swap_replay_fetch() {
        let mut adapter = PageCdpAdapter::with_target_id(Duration::from_secs(1), "target-1");
        adapter.alias_main_frame_to_target = true;
        adapter.remember_frame_origins(
            &json!({"frame":{"id":"webkit-1","securityOrigin":"https://a.test"}}),
        );
        adapter.frame_id = Some("webkit-1".into());
        adapter.incoming(json!({
            "method": "Runtime.executionContextCreated",
            "params": {"context": {"id": 5, "type": "normal", "name": "", "frameId": "webkit-1"}}
        }));

        let add_binding = adapter.outgoing(json!({
            "id": 1,
            "method": "Runtime.addBinding",
            "params": {"name": "sendToHost"}
        }));
        assert_eq!(add_binding.client[0], json!({"id": 1, "result": {}}));
        assert!(add_binding
            .wire
            .iter()
            .any(|m| m["method"] == "Page.setBootstrapScript"
                && m["params"]["source"]
                    .as_str()
                    .unwrap()
                    .contains("sendToHost")));

        let binding_ev = adapter.incoming(json!({
            "method": "Console.messageAdded",
            "params": {
                "message": {
                    "source": "console-api",
                    "type": "log",
                    "level": "debug",
                    "parameters": [
                        {"type": "string", "value": BINDING_MARKER},
                        {"type": "string", "value": "sendToHost"},
                        {"type": "string", "value": "hello"},
                        {"type": "number", "value": 5}
                    ]
                }
            }
        }));
        assert_eq!(
            binding_ev.client[0],
            json!({
                "method": "Runtime.bindingCalled",
                "params": {"name": "sendToHost", "payload": "hello", "executionContextId": 5}
            })
        );

        let init = adapter.outgoing(json!({
            "id": 2,
            "method": "Page.addScriptToEvaluateOnNewDocument",
            "params": {"source": "window.__init = true;", "runImmediately": true}
        }));
        assert_eq!(init.wire[0]["method"], "Page.setBootstrapScript");
        assert!(init.wire[0]["params"]["source"]
            .as_str()
            .unwrap()
            .contains("window.__init = true;"));
        assert!(init.wire.iter().any(|m| m["method"] == "Runtime.evaluate"
            && m["params"]["expression"] == "window.__init = true;"));
        let init_ack = adapter.incoming(json!({"id": init.wire[0]["id"], "result": {}}));
        let script_id = init_ack.client[0]["result"]["identifier"]
            .as_str()
            .unwrap()
            .to_owned();

        // Isolated world routes evaluations back to the real frame context.
        let iso = adapter.outgoing(json!({
            "id": 3,
            "method": "Page.createIsolatedWorld",
            "params": {"frameId": "target-1", "worldName": "utility"}
        }));
        assert_eq!(iso.client[0]["method"], "Runtime.executionContextCreated");
        assert_eq!(
            iso.client[0]["params"]["context"]["auxData"]["frameId"],
            "target-1"
        );
        let iso_ctx = iso.client[1]["result"]["executionContextId"]
            .as_i64()
            .unwrap();
        let iso_eval = adapter.outgoing(json!({
            "id": 4,
            "method": "Runtime.evaluate",
            "params": {"expression": "1+1", "contextId": iso_ctx}
        }));
        assert_eq!(iso_eval.wire[0]["params"]["contextId"], 5);

        // Enable Fetch and trigger process swap.
        let fetch_add = adapter.outgoing(json!({"id": 5, "method": "Fetch.enable"}));
        let fetch_on = adapter.incoming(json!({"id": fetch_add.wire[0]["id"], "result": {}}));
        adapter.incoming(json!({"id": fetch_on.wire[0]["id"], "result": {}}));

        let swap = adapter.incoming(json!({
            "method": "Target.didCommitProvisionalTarget",
            "params": {"newTargetId": "page-2"}
        }));
        assert_eq!(swap.client[0]["method"], "Runtime.executionContextsCleared");
        assert!(swap
            .wire
            .iter()
            .any(|m| m["method"] == "Page.setBootstrapScript"
                && m["params"]["source"]
                    .as_str()
                    .unwrap()
                    .contains("window.__init = true;")));
        assert!(swap
            .wire
            .iter()
            .any(|m| m["method"] == "Network.addInterception"));
        assert!(swap
            .wire
            .iter()
            .any(|m| m["method"] == "Network.setInterceptionEnabled"
                && m["params"]["enabled"] == true));

        let rm = adapter.outgoing(json!({
            "id": 6,
            "method": "Page.removeScriptToEvaluateOnNewDocument",
            "params": {"identifier": script_id}
        }));
        assert_eq!(rm.wire[0]["method"], "Page.setBootstrapScript");
        assert!(!rm.wire[0]["params"]["source"]
            .as_str()
            .unwrap()
            .contains("window.__init = true;"));
    }

    #[test]
    fn page_navigate_handles_redirects_hash_data_failure_history_and_loader_id_mapping() {
        let mut adapter = PageCdpAdapter::with_target_id(Duration::from_secs(1), "target-1");
        adapter.alias_main_frame_to_target = true;

        // data: URL fails fast without issuing Runtime.evaluate.
        let data_req = adapter.outgoing(json!({
            "id": 1,
            "method": "Page.navigate",
            "params": {"url": "data:text/html,hi"}
        }));
        let data_res = adapter.incoming(json!({
            "id": data_req.wire[0]["id"],
            "result": {"frameTree": {"frame": {"id": "wk-1", "url": "https://example.com"}}}
        }));
        assert!(data_res.wire.is_empty());
        assert_eq!(data_res.client[0]["result"]["frameId"], "target-1");
        assert!(data_res.client[0]["result"]["errorText"]
            .as_str()
            .unwrap()
            .contains("data:"));

        // #hash navigation emits navigatedWithinDocument and answers without loaderId.
        let hash_req = adapter.outgoing(json!({
            "id": 2,
            "method": "Page.navigate",
            "params": {"url": "https://example.com/#part"}
        }));
        let hash_res = adapter.incoming(json!({
            "id": hash_req.wire[0]["id"],
            "result": {"frameTree": {"frame": {"id": "wk-1", "url": "https://example.com/"}}}
        }));
        assert_eq!(hash_res.client[0]["method"], "Page.navigatedWithinDocument");
        assert_eq!(hash_res.client[0]["params"]["frameId"], "target-1");
        assert_eq!(
            hash_res.client[0]["params"]["url"],
            "https://example.com/#part"
        );
        assert_eq!(hash_res.client[1]["result"], json!({"frameId": "target-1"}));

        // Redirect http -> https with trailing slash commits the pending navigate.
        let redir_req = adapter.outgoing(json!({
            "id": 3,
            "method": "Page.navigate",
            "params": {"url": "http://example.com"}
        }));
        let redir_eval = adapter.incoming(json!({
            "id": redir_req.wire[0]["id"],
            "result": {"frameTree": {"frame": {"id": "wk-1", "url": "https://example.com/"}}}
        }));
        adapter.incoming(json!({"id": redir_eval.wire[0]["id"], "result": {}}));
        let redir_done = adapter.incoming(json!({
            "method": "Page.frameNavigated",
            "params": {"frame": {"id": "wk-1", "url": "https://example.com/", "loaderId": "99"}}
        }));
        assert_eq!(redir_done.client[0]["id"], 3);
        assert_eq!(
            redir_done.client[0]["result"],
            json!({"frameId": "target-1", "loaderId": "loader-99"})
        );

        // Network.loadingFailed resolves pending navigation with errorText & loader- requestId.
        let fail_req = adapter.outgoing(json!({
            "id": 4,
            "method": "Page.navigate",
            "params": {"url": "https://down.test/"}
        }));
        let fail_eval = adapter.incoming(json!({
            "id": fail_req.wire[0]["id"],
            "result": {"frameTree": {"frame": {"id": "wk-1", "url": "https://example.com/"}}}
        }));
        adapter.incoming(json!({"id": fail_eval.wire[0]["id"], "result": {}}));
        let sent_doc = adapter.incoming(json!({
            "method": "Network.requestWillBeSent",
            "params": {"requestId": "req-7", "loaderId": "42", "frameId": "wk-1", "type": "Document", "request": {"url": "https://down.test/"}}
        }));
        assert_eq!(sent_doc.client[0]["params"]["requestId"], "loader-42");
        assert_eq!(sent_doc.client[0]["params"]["loaderId"], "loader-42");
        assert_eq!(sent_doc.client[0]["params"]["frameId"], "target-1");

        // Reverse lookup maps loader-42 back to device req-7.
        let body_req = adapter.outgoing(json!({
            "id": 5,
            "method": "Network.getResponseBody",
            "params": {"requestId": "loader-42"}
        }));
        assert_eq!(body_req.wire[0]["params"]["requestId"], "req-7");

        let failed = adapter.incoming(json!({
            "method": "Network.loadingFailed",
            "params": {"requestId": "req-7", "canceled": false}
        }));
        assert_eq!(failed.client[0]["id"], 4);
        assert_eq!(
            failed.client[0]["result"],
            json!({"frameId": "target-1", "errorText": "net::ERR_FAILED"})
        );
        assert_eq!(failed.client[1]["params"]["requestId"], "loader-42");

        // Navigation history and entry traversal.
        let hist = adapter.outgoing(json!({"id": 6, "method": "Page.getNavigationHistory"}));
        let hist_res = adapter.incoming(json!({
            "id": hist.wire[0]["id"],
            "result": {"result": {"type": "object", "value": {"length": 2, "urls": ["https://a.test/", "https://b.test/"], "index": 1, "href": "https://b.test/", "title": "B"}}}
        }));
        assert_eq!(hist_res.client[0]["result"]["currentIndex"], 1);
        assert_eq!(
            hist_res.client[0]["result"]["entries"][0]["url"],
            "https://a.test/"
        );
        let go = adapter.outgoing(
            json!({"id": 7, "method": "Page.navigateToHistoryEntry", "params": {"entryId": 0}}),
        );
        assert_eq!(go.client[0], json!({"id": 7, "result": {}}));
        assert_eq!(go.wire[0]["params"]["expression"], "history.go(-1)");
    }

    #[test]
    fn cookies_emulated_conditions_and_dom_describe_node_translate_cleanly() {
        let mut adapter = adapter();
        let get_cookies = adapter.outgoing(json!({"id": 1, "method": "Storage.getCookies"}));
        assert_eq!(get_cookies.wire[0]["method"], "Page.getCookies");
        let got = adapter.incoming(json!({
            "id": get_cookies.wire[0]["id"],
            "result": {
                "cookies": [
                    {"name": "sid", "value": "abc", "session": true, "expires": 0},
                    {"name": "pref", "value": "1", "session": false, "expires": 1_700_000_000_000.0}
                ]
            }
        }));
        assert_eq!(got.client[0]["result"]["cookies"][0]["expires"], -1);
        assert_eq!(got.client[0]["result"]["cookies"][0]["size"], 6);
        assert_eq!(
            got.client[0]["result"]["cookies"][1]["expires"],
            1_700_000_000.0
        );

        let set_cookie = adapter.outgoing(json!({
            "id": 2,
            "method": "Network.setCookie",
            "params": {"name": "tok", "value": "xyz", "url": "https://example.com/app", "expires": 1_700_000_000.0}
        }));
        assert_eq!(set_cookie.wire[0]["method"], "Page.setCookie");
        assert_eq!(
            set_cookie.wire[0]["params"]["cookie"]["domain"],
            "example.com"
        );
        assert_eq!(set_cookie.wire[0]["params"]["cookie"]["path"], "/");
        assert_eq!(set_cookie.wire[0]["params"]["cookie"]["secure"], true);
        assert_eq!(set_cookie.wire[0]["params"]["cookie"]["session"], false);
        assert_eq!(
            set_cookie.wire[0]["params"]["cookie"]["expires"],
            1_700_000_000_000.0
        );
        let set_ack = adapter.incoming(json!({"id": set_cookie.wire[0]["id"], "result": {}}));
        assert_eq!(set_ack.client[0]["result"], json!({"success": true}));

        let offline = adapter.outgoing(json!({
            "id": 3,
            "method": "Network.emulateNetworkConditions",
            "params": {"offline": true, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1}
        }));
        assert_eq!(offline.client[0]["error"]["code"], -32000);

        let throttle = adapter.outgoing(json!({
            "id": 4,
            "method": "Network.emulateNetworkConditions",
            "params": {"offline": false, "latency": 120.4, "downloadThroughput": 50000.6, "uploadThroughput": 10000}
        }));
        assert_eq!(throttle.wire[0]["method"], "Network.setEmulatedConditions");
        assert_eq!(
            throttle.wire[0]["params"],
            json!({"bandwidth": 50001, "latency": 120})
        );
        adapter.incoming(json!({"id": throttle.wire[0]["id"], "result": {}}));

        // DOM.describeNode on an iframe correlates with the frame tree.
        let desc = adapter.outgoing(json!({
            "id": 5,
            "method": "DOM.describeNode",
            "params": {"objectId": "{\"injectedScriptId\":1,\"id\":9}"}
        }));
        assert_eq!(desc.wire[0]["method"], "Runtime.callFunctionOn");
        let desc_tree = adapter.incoming(json!({
            "id": desc.wire[0]["id"],
            "result": {"result": {"type": "object", "value": {"nodeName": "IFRAME", "localName": "iframe", "nodeType": 1, "isFrame": true, "index": 0, "name": "pay", "url": "https://pay.test/"}}}
        }));
        assert_eq!(desc_tree.wire[0]["method"], "Page.getResourceTree");
        let described = adapter.incoming(json!({
            "id": desc_tree.wire[0]["id"],
            "result": {"frameTree": {"frame": {"id": "main", "url": "https://a.test/"}, "childFrames": [{"frame": {"id": "child-pay", "parentId": "main", "name": "pay", "url": "https://pay.test/"}}]}}
        }));
        assert_eq!(
            described.client[0]["result"]["node"]["frameId"],
            "child-pay"
        );
        assert_eq!(described.client[0]["result"]["node"]["localName"], "iframe");

        // DOM.describeNode on a Document node succeeds without tagName.
        let doc_desc = adapter.outgoing(json!({
            "id": 6,
            "method": "DOM.describeNode",
            "params": {"objectId": "{\"injectedScriptId\":1,\"id\":10}"}
        }));
        let doc_res = adapter.incoming(json!({
            "id": doc_desc.wire[0]["id"],
            "result": {"result": {"type": "object", "value": {"nodeName": "#document", "localName": "", "nodeType": 9}}}
        }));
        assert_eq!(doc_res.client[0]["result"]["node"]["nodeType"], 9);
        assert_eq!(doc_res.client[0]["result"]["node"]["nodeName"], "#document");
    }

    #[test]
    fn repl_mode_rewrites_expression_and_respects_console_rewrite_toggle() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(2));
        let rewritten = adapter.outgoing(json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {
                "expression": "let x = 41; x + 1",
                "replMode": true
            }
        }));
        assert!(rewritten.wire[0]["params"].get("replMode").is_none());
        let expr = rewritten.wire[0]["params"]["expression"].as_str().unwrap();
        assert_ne!(expr, "let x = 41; x + 1");
        assert!(expr.contains("x = 41"));

        // Top-level await auto-enables awaitPromise settlement.
        let awaited = adapter.outgoing(json!({
            "id": 2,
            "method": "Runtime.evaluate",
            "params": {
                "expression": "await Promise.resolve(42)",
                "replMode": true
            }
        }));
        let await_expr = awaited.wire[0]["params"]["expression"].as_str().unwrap();
        assert!(await_expr.contains("(async () => {"));
        let settle = adapter.incoming(json!({
            "id": awaited.wire[0]["id"],
            "result": {"result": {"type": "object", "objectId": "obj-1"}}
        }));
        assert_eq!(settle.wire[0]["method"], "Runtime.callFunctionOn");
        assert_eq!(settle.wire[0]["params"]["awaitPromise"], true);

        adapter.set_console_rewrite(false);
        let raw = adapter.outgoing(json!({
            "id": 3,
            "method": "Runtime.evaluate",
            "params": {
                "expression": "let y = 7; y",
                "replMode": true
            }
        }));
        assert!(raw.wire[0]["params"].get("replMode").is_none());
        assert_eq!(raw.wire[0]["params"]["expression"], "let y = 7; y");
    }

    #[test]
    fn page_adapter_integrates_debugger_commands_and_events() {
        let mut adapter = PageCdpAdapter::new(Duration::from_secs(2));
        let enabled = adapter.outgoing(json!({"id": 1, "method": "Debugger.enable"}));
        assert_eq!(enabled.wire.len(), 3);
        assert_eq!(enabled.wire[0]["method"], "Debugger.enable");
        assert_eq!(enabled.wire[1]["method"], "Debugger.setBreakpointsActive");
        assert_eq!(
            enabled.wire[2]["method"],
            "Debugger.setPauseOnDebuggerStatements"
        );
        let reply = adapter.incoming(json!({"id": enabled.wire[0]["id"], "result": {}}));
        assert_eq!(reply.client[0]["id"], 1);

        let skip = adapter.outgoing(json!({
            "id": 2,
            "method": "Debugger.setSkipAllPauses",
            "params": {"skip": true}
        }));
        assert_eq!(skip.wire[0]["method"], "Debugger.setBreakpointsActive");
        assert_eq!(skip.wire[0]["params"]["active"], false);

        let set_var = adapter.outgoing(json!({
            "id": 3,
            "method": "Debugger.setVariableValue",
            "params": {
                "scopeNumber": 0,
                "variableName": "count",
                "newValue": {"value": 9},
                "callFrameId": "frame-1"
            }
        }));
        assert_eq!(set_var.wire[0]["method"], "Debugger.evaluateOnCallFrame");
        let set_var_ok = adapter.incoming(json!({
            "id": set_var.wire[0]["id"],
            "result": {"result": {"type": "number", "value": 9}}
        }));
        assert_eq!(set_var_ok.client[0]["id"], 3);
        assert_eq!(set_var_ok.client[0]["result"], json!({}));

        let paused = adapter.incoming(json!({
            "method": "Debugger.paused",
            "params": {
                "reason": "other",
                "callFrames": [{
                    "callFrameId": "cf-1",
                    "functionName": "run",
                    "location": {"scriptId": "1", "lineNumber": 2},
                    "scopeChain": [{"type": "closure", "object": {"objectId": "o-1"}}]
                }]
            }
        }));
        assert_eq!(paused.client[0]["method"], "Debugger.paused");
        let resumed = adapter.incoming(json!({"method": "Debugger.resumed", "params": {}}));
        assert_eq!(resumed.client[0]["method"], "Debugger.resumed");
        // Duplicate resumed is suppressed when already resumed.
        assert!(adapter
            .incoming(json!({"method": "Debugger.resumed", "params": {}}))
            .client
            .is_empty());
    }
}
