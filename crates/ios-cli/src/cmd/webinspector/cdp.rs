//! CDP HTTP/WebSocket adaptation and bridge task ownership.
//! WebInspector wire/Target state remains in ios-core sessions.
use super::connection::InspectorConnection;
use super::diagnostics::diagnostic_cdp_response;
use super::http::{cdp_reload_policy, serve, server_state, AppError, ServerState};
use super::tasks::control::Budget;
use super::workflows::{find_page_by_id, is_inspectable_page_type, page_target_id};
use super::PAGE_DISCOVERY_IDLE;
use crate::access::{Admission, HttpBoundaryArgs, Principal, ServerAccessArgs};
use anyhow::{anyhow, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::{SinkExt, StreamExt};
use ios_core::webinspector::cdp_browser::{
    self, BrowserCdpAction, BrowserCdpState, BrowserDiscoveryKnowledge, JsContextCdpAdapter,
};
use ios_core::webinspector::cdp_page::PageCdpAdapter;
use ios_core::webinspector::{
    ApplicationPage, InspectorSession, InspectorSessionEvent, WebInspectorClient,
    WebInspectorEvent, WirType,
};
use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex, Notify, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

mod browser_tasks;
#[cfg(test)]
use browser_tasks::stop_browser_page;
use browser_tasks::{report_cleanup, stop_browser_pages, BrowserPageCleanup, BrowserPageSession};

const MAX_CDP_CLIENT_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const CDP_TARGET_POLL: Duration = Duration::from_secs(2);
const CDP_PAGE_CHANNEL: usize = 64;
const CDP_PAGE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const AUTO_ATTACH_GRACE: Duration = Duration::from_secs(3);
const ATTACH_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const NEW_TARGET_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TARGET_TIMEOUT: Duration = Duration::from_secs(3);
const TARGET_OP_POLL_INTERVAL: Duration = Duration::from_millis(200);
const INDEX_POLL_INTERVAL_MS: u64 = 750;
const MAX_CDP_PAGE_LOCKS: usize = 4096;
static CDP_PAGE_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
static CDP_PAGE_TAKEOVERS: OnceLock<Mutex<HashMap<String, watch::Sender<bool>>>> = OnceLock::new();

struct PageTakeoverGuard {
    target_id: String,
    sender: watch::Sender<bool>,
}

impl PageTakeoverGuard {
    async fn register(target_id: &str) -> (Self, watch::Receiver<bool>) {
        let map = CDP_PAGE_TAKEOVERS.get_or_init(|| Mutex::new(HashMap::new()));
        let (sender, receiver) = watch::channel(false);
        let mut guard = map.lock().await;
        if !guard.contains_key(target_id) && guard.len() >= MAX_CDP_PAGE_LOCKS {
            guard.retain(|_, tx| !tx.is_closed());
        }
        guard.insert(target_id.to_string(), sender.clone());
        (
            Self {
                target_id: target_id.to_string(),
                sender,
            },
            receiver,
        )
    }

    async fn unregister(self) {
        let map = CDP_PAGE_TAKEOVERS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().await;
        if guard
            .get(&self.target_id)
            .is_some_and(|current| current.same_channel(&self.sender))
        {
            guard.remove(&self.target_id);
        }
    }
}

async fn request_cdp_page_takeover(target_id: &str) {
    let map = CDP_PAGE_TAKEOVERS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(sender) = map.lock().await.get(target_id) {
        let _ = sender.send(true);
    }
}

pub(super) async fn lock_cdp_page(
    target_id: &str,
    timeout_duration: Duration,
) -> Result<OwnedMutexGuard<()>> {
    let locks = CDP_PAGE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks.lock().await;
    if !map.contains_key(target_id) && map.len() >= MAX_CDP_PAGE_LOCKS {
        map.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    if !map.contains_key(target_id) && map.len() >= MAX_CDP_PAGE_LOCKS {
        return Err(anyhow!("too many concurrent CDP page locks"));
    }
    let lock = map.entry(target_id.to_string()).or_default().clone();
    drop(map);
    Ok(tokio::time::timeout(timeout_duration, lock.lock_owned()).await?)
}

#[derive(Debug, Clone, Serialize)]
struct CdpTargetDescriptor {
    description: String,
    id: String,
    title: String,
    #[serde(rename = "type")]
    target_type: String,
    url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: String,
    #[serde(rename = "devtoolsFrontendUrl")]
    #[serde(skip_serializing_if = "Option::is_none")]
    devtools_frontend_url: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_cdp_server(
    udid: &str,
    host: String,
    port: u16,
    timeout: Duration,
    console_rewrite: bool,
    access: ServerAccessArgs,
    boundary: HttpBoundaryArgs,
) -> Result<()> {
    let (listener, mut state, boundary) =
        server_state(udid, &host, port, timeout, access, boundary).await?;
    state.console_rewrite = console_rewrite;
    serve(
        listener,
        boundary
            .with_devtools_origin(true)
            .protect(cdp_router(state), crate::http_diagnostics::ErrorShape::Cdp),
    )
    .await
}

pub(super) fn cdp_router(state: ServerState) -> Router {
    let admission = Admission::debug(
        state.access.clone(),
        crate::http_diagnostics::ErrorShape::Cdp,
        state.udid.clone(),
    );
    Router::new()
        .route("/", get(cdp_index))
        .route("/json", get(cdp_targets))
        .route("/json/list", get(cdp_targets))
        .route("/json/version", get(cdp_version))
        .route("/json/version/", get(cdp_version))
        .route("/devtools/page/:page_id", get(cdp_page_ws))
        .route("/devtools/browser/:browser_id", get(cdp_browser_ws))
        .route("/auth/reload", post(cdp_reload_policy))
        .with_state(state)
        .merge(admission.ticket_routes())
        .layer(axum::middleware::from_fn_with_state(
            crate::http_diagnostics::ErrorShape::Cdp,
            crate::http_diagnostics::rejections,
        ))
        .layer(axum::middleware::from_fn_with_state(
            admission,
            crate::access::admission,
        ))
}

async fn cdp_index(State(state): State<ServerState>) -> impl IntoResponse {
    let initial = load_open_pages(&state)
        .await
        .ok()
        .map(|pages| cdp_target_descriptors(&pages, &state.cdp_host, state.cdp_port));
    let html = render_cdp_index_html(
        &state.cdp_host,
        state.cdp_port,
        &state.udid,
        initial.as_deref(),
    );
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        html,
    )
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn encode_ws_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn devtools_launch_url(descriptor: &CdpTargetDescriptor) -> String {
    if let Some(frontend) = descriptor.devtools_frontend_url.as_deref() {
        return frontend.to_string();
    }
    let page = if descriptor.target_type == "node" {
        "js_app.html"
    } else {
        "inspector.html"
    };
    let ws = descriptor
        .web_socket_debugger_url
        .strip_prefix("ws://")
        .unwrap_or(&descriptor.web_socket_debugger_url);
    format!(
        "devtools://devtools/bundled/{page}?ws={}",
        encode_ws_query_value(ws)
    )
}

fn render_cdp_index_html(
    host: &str,
    port: u16,
    udid: &str,
    initial_targets: Option<&[CdpTargetDescriptor]>,
) -> String {
    let device_label = ios_core::redaction::diagnostic_id(udid).to_string();
    let endpoint = format!("{host}:{port}");
    let mut items = String::new();
    match initial_targets {
        Some(targets) if !targets.is_empty() => {
            for target in targets {
                let kind_label = if target.target_type == "node" {
                    "JSContext"
                } else {
                    "Page"
                };
                let kind_class = if target.target_type == "node" {
                    "jscontext"
                } else {
                    "page"
                };
                let title = if target.title.is_empty() {
                    if target.url.is_empty() {
                        &target.id
                    } else {
                        &target.url
                    }
                } else {
                    &target.title
                };
                let href = devtools_launch_url(target);
                items.push_str(&format!(
                    "<li class=\"target\"><span class=\"kind {kind_class}\">{kind_label}</span>\
                     <a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{}</a>\
                     <small>{}</small><small class=\"ws\">{}</small></li>",
                    escape_html(&href),
                    escape_html(title),
                    escape_html(&target.url),
                    escape_html(&target.web_socket_debugger_url),
                ));
            }
        }
        _ => {
            items.push_str("<p class=\"empty\">No inspectable pages. Open a page in Safari.</p>");
        }
    }
    let initial_offline = if initial_targets.is_none() {
        ""
    } else {
        " hidden"
    };
    let pause_hint = "Pause-on-launch is not toggled live by this CLI bridge; attach via --devtools / browser Target.setAutoAttach.";
    let auth_hint = "Requests use the same HttpBoundary and bearer-token / --local-unauthenticated middleware as /json/list.";
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>ios-cli Web Inspector ({endpoint_esc})</title>\
<style>\
:root{{color-scheme:light dark;--bg:#f5f5f7;--card:#fff;--text:#1d1d1f;--muted:#6e6e73;--line:#e5e5ea;--accent:#0a84ff;--page:#dbeafe;--page-text:#1e40af;--js:#fef3c7;--js-text:#92400e;--held:#fecaca;--held-text:#7f1d1d}}\
@media(prefers-color-scheme:dark){{:root{{--bg:#1c1c1e;--card:#2c2c2e;--text:#f5f5f7;--muted:#98989d;--line:#3a3a3c;--page:#1e3a8a;--page-text:#bfdbfe;--js:#78350f;--js-text:#fde68a;--held:#7f1d1d;--held-text:#fecaca}}}}\
*{{box-sizing:border-box}}body{{margin:0;background:var(--bg);color:var(--text);font:13px/1.4 -apple-system,BlinkMacSystemFont,\"Segoe UI\",Roboto,Helvetica,Arial,sans-serif}}\
main{{max-width:760px;margin:0 auto;padding:18px 16px 32px}}\
header{{display:flex;flex-wrap:wrap;align-items:center;gap:8px 16px;margin-bottom:12px}}\
h1{{font-size:17px;font-weight:600;margin:0;flex:1 1 100%}}h1 small{{display:block;font-size:12px;font-weight:400;color:var(--muted)}}\
.toggle{{display:inline-flex;align-items:center;gap:6px;font-size:12px;color:var(--muted);cursor:help}}\
input.filter{{flex-basis:100%;padding:6px 10px;border-radius:8px;border:1px solid var(--line);background:var(--card);color:var(--text)}}\
ul.targets{{list-style:none;margin:0;padding:0;display:grid;gap:6px}}\
li.target{{background:var(--card);border:1px solid var(--line);border-radius:8px;padding:8px 12px;display:grid;grid-template-columns:auto 1fr;column-gap:10px;row-gap:2px;align-items:center}}\
.kind{{grid-row:1/span 3;font-size:10px;font-weight:600;letter-spacing:.04em;text-transform:uppercase;padding:2px 7px;border-radius:999px;white-space:nowrap}}\
.kind.page{{background:var(--page);color:var(--page-text)}}.kind.jscontext{{background:var(--js);color:var(--js-text)}}\
li.target a{{color:var(--accent);font-weight:500;text-decoration:none;overflow-wrap:anywhere}}li.target a:hover{{text-decoration:underline}}\
li.target small{{color:var(--muted);font-size:11.5px;overflow-wrap:anywhere}}\
p.empty{{color:var(--muted);text-align:center;padding:24px 0}}\
p.offline{{margin:0 0 12px;padding:8px 12px;border-radius:8px;background:var(--held);color:var(--held-text)}}\
main.offline #targets{{opacity:.5}}\
</style>\
<main{main_cls}><header>\
<h1>Web Inspector<small>ios-cli &middot; {endpoint_esc} &middot; device {device_esc}</small></h1>\
<label class=\"toggle\" title=\"{pause_title}\"><input type=\"checkbox\" disabled>Auto-pause JSContexts</label>\
<label class=\"toggle\" title=\"{auth_title}\"><input type=\"checkbox\" checked disabled>Protected endpoint</label>\
<input class=\"filter\" id=\"filter\" type=\"search\" placeholder=\"Filter by title, URL, type, or target id\" aria-label=\"Filter targets\" autocomplete=\"off\">\
</header>\
<p class=\"offline\" id=\"offline\"{initial_offline}>The bridge is not responding. This list may be out of date, and its links may not open.</p>\
<div id=\"targets\"><ul class=\"targets\" id=\"target-list\">{items}</ul></div>\
</main>\
<script>(function(){{\
const main=document.querySelector('main'),offline=document.getElementById('offline'),container=document.getElementById('targets'),filter=document.getElementById('filter');\
let lastTargets=[];\
function launchUrl(t){{if(t.devtoolsFrontendUrl)return t.devtoolsFrontendUrl;const p=t.type==='node'?'js_app.html':'inspector.html';const ws=(t.webSocketDebuggerUrl||'').replace(/^ws:\\/\\//,'');return 'devtools://devtools/bundled/'+p+'?ws='+encodeURIComponent(ws);}}\
function render(list){{\
const words=filter.value.toLowerCase().split(/\\s+/).filter(Boolean);\
const ul=document.createElement('ul');ul.className='targets';ul.id='target-list';\
let count=0;\
for(const t of list){{\
const hay=[t.title||'',t.url||'',t.type||'',t.id||''].join(' ').toLowerCase();\
if(!words.every((w)=>hay.includes(w)))continue;\
count++;\
const li=document.createElement('li');li.className='target';\
const kind=document.createElement('span');kind.className='kind '+(t.type==='node'?'jscontext':'page');kind.textContent=t.type==='node'?'JSContext':'Page';\
const a=document.createElement('a');a.href=launchUrl(t);a.target='_blank';a.rel='noopener noreferrer';a.textContent=t.title||t.url||t.id||'page';\
const u=document.createElement('small');u.textContent=t.url||'';\
const ws=document.createElement('small');ws.className='ws';ws.textContent=t.webSocketDebuggerUrl||'';\
li.append(kind,a,u,ws);ul.appendChild(li);\
}}\
container.textContent='';\
if(count===0){{const p=document.createElement('p');p.className='empty';p.textContent='No inspectable pages. Open a page in Safari.';container.appendChild(p);}}else{{container.appendChild(ul);}}\
}}\
filter.addEventListener('input',()=>render(lastTargets));\
function setOffline(gone){{offline.hidden=!gone;main.classList.toggle('offline',gone);}}\
async function poll(){{\
if(!document.hidden){{\
try{{const resp=await fetch('/json/list',{{cache:'no-store'}});if(!resp.ok)throw new Error('http');const data=await resp.json();setOffline(false);lastTargets=Array.isArray(data)?data:[];render(lastTargets);}}\
catch(_e){{setOffline(true);}}\
}}\
setTimeout(poll,{INDEX_POLL_INTERVAL_MS});\
}}\
setTimeout(poll,{INDEX_POLL_INTERVAL_MS});\
}})();</script></html>",
        endpoint_esc = escape_html(&endpoint),
        device_esc = escape_html(&device_label),
        pause_title = escape_html(pause_hint),
        auth_title = escape_html(auth_hint),
        main_cls = if initial_targets.is_none() {
            " class=\"offline\""
        } else {
            ""
        },
        initial_offline = initial_offline,
        items = items,
        INDEX_POLL_INTERVAL_MS = INDEX_POLL_INTERVAL_MS,
    )
}

async fn cdp_targets(
    State(state): State<ServerState>,
) -> Result<Json<Vec<CdpTargetDescriptor>>, AppError> {
    let pages = load_open_pages(&state).await?;
    Ok(Json(cdp_target_descriptors(
        &pages,
        &state.cdp_host,
        state.cdp_port,
    )))
}

pub(super) async fn cdp_version(State(state): State<ServerState>) -> Json<JsonValue> {
    Json(json!({
        "Browser": "Safari",
        "Protocol-Version": "1.1",
        "User-Agent": "ios-cli",
        "webSocketDebuggerUrl": format!("ws://{}:{}/devtools/browser/ios-cli", state.cdp_host, state.cdp_port),
    }))
}

async fn cdp_page_ws(
    ws: WebSocketUpgrade,
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Path(page_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    Ok(ws
        .max_frame_size(MAX_CDP_CLIENT_MESSAGE_BYTES)
        .max_message_size(MAX_CDP_CLIENT_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            if let Err(error) =
                handle_cdp_socket(socket, &state, &page_id, principal.revoked()).await
            {
                let _ = crate::output::write_error_line(format_args!(
                    "cdp bridge closed with error: {}",
                    crate::output::error_message(&error)
                ));
            }
        }))
}

async fn handle_cdp_socket(
    socket: WebSocket,
    server: &ServerState,
    page_id: &str,
    stop: impl std::future::Future<Output = ()> + Send,
) -> Result<()> {
    let signal = async {
        stop.await;
        Ok::<(), std::io::Error>(())
    };
    tokio::pin!(signal);
    let timeout = server.timeout;
    let budget = Budget::new(timeout, "CDP page setup")?;
    let (_page_guard, _device, mut client, mut session, mut js_adapter) = budget
        .drive(
            Box::pin(async {
                request_cdp_page_takeover(page_id).await;
                let guard = lock_cdp_page(page_id, budget.remaining()?).await?;
                let InspectorConnection { device, stream } = server
                    .source
                    .connect(&server.udid, budget.remaining()?)
                    .await?;
                let mut client = WebInspectorClient::new(stream);
                if device.is_some() {
                    client.set_send_trailing_blank_frame(true);
                }
                let remaining = budget.cap(&mut client)?;
                client.start_preserving_errors(remaining).await?;
                let (application_id, page) =
                    discover_cdp_page(&mut client, page_id, budget).await?;
                let mut session = InspectorSession::new(application_id, page.id);
                let js_adapter = (page.page_type == WirType::JavaScript).then(|| {
                    let mut adapter = JsContextCdpAdapter::default();
                    adapter.set_console_rewrite(server.console_rewrite);
                    adapter
                });
                let remaining = budget.cap(&mut client)?;
                session
                    .attach_unpaused(
                        &mut client,
                        page.page_type != WirType::JavaScript,
                        remaining,
                    )
                    .await?;
                client.set_operation_timeout(None);
                Ok((guard, device, client, session, js_adapter))
            }),
            &mut signal,
        )
        .await?;

    let (takeover_guard, mut takeover_rx) = PageTakeoverGuard::register(page_id).await;
    let takeover = async {
        loop {
            if *takeover_rx.borrow() {
                return;
            }
            if takeover_rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    let mut page_adapter = js_adapter.is_none().then(|| {
        let mut adapter = PageCdpAdapter::new(timeout);
        adapter.set_console_rewrite(server.console_rewrite);
        adapter
    });
    let client_in_progress = client.in_progress_handle();
    let (mut sender, mut receiver) = socket.split();
    let mut taken_over = false;
    let bridge_result = tokio::select! {
        biased;
        _ = &mut signal => Err(anyhow::Error::new(ios_core::OperationCancelled::new())
            .context("CDP page authorization revoked")),
        _ = takeover => {
            taken_over = true;
            Ok(())
        }
        result = async {
        loop {
            // Each message turn yields back to the directly owned lease
            // control while preserving the existing unbiased traffic choice.
            tokio::task::yield_now().await;
            let translation_deadline = page_adapter.as_ref().and_then(PageCdpAdapter::next_deadline);
            tokio::select! {
                biased;
                inbound = std::future::poll_fn(|cx| {
                    if client_in_progress.load(std::sync::atomic::Ordering::Acquire) {
                        std::task::Poll::Pending
                    } else {
                        receiver.poll_next_unpin(cx)
                    }
                }) => {
                    match inbound {
                        Some(Ok(Message::Text(text))) => {
                            let message: JsonValue = serde_json::from_str(text.as_ref())?;
                            if let Some(error) = cdp_browser::unverified_page_error(&message) {
                                sender.send(Message::Text(error.to_string())).await?;
                                continue;
                            }
                            if let Some(error) = js_adapter.as_ref().and_then(|adapter| adapter.invalid_context_response(&message)) {
                                sender.send(Message::Text(error.to_string())).await?;
                                continue;
                            }
                            let outgoing = if let Some(adapter) = &mut js_adapter {
                                adapter.outgoing(message)
                            } else { vec![message] };
                            for message in outgoing {
                                if let Some(adapter) = &mut page_adapter {
                                    let translated = adapter.outgoing(message);
                                    for response in translated.client { sender.send(Message::Text(response.to_string())).await?; }
                                    for wire in translated.wire { session.send_bridge_message(&mut client, &wire).await?; }
                                    if !adapter.is_usable() { return Err(ios_core::CoreError::Protocol("CDP page translation detached".into()).into()); }
                                } else { session.send_bridge_message(&mut client, &message).await?; }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(error)) => return Err(error.into()),
                    }
                }
                expired = async {
                    match translation_deadline {
                        Some(at) => tokio::time::timeout_at(at.into(), std::future::pending::<()>()).await.unwrap_err(),
                        None => std::future::pending::<tokio::time::error::Elapsed>().await,
                    }
                } => {
                    // A periodic timer must never drop a partial native read.
                    // Only a real outstanding command deadline may interrupt it.
                    if !client.is_usable() { return Err(anyhow::Error::new(expired).context("CDP translated command deadline expired during native IO")); }
                    if let Some(adapter) = &mut page_adapter {
                        for message in adapter.expired() { sender.send(Message::Text(message.to_string())).await?; }
                        if !adapter.is_usable() { return Err(ios_core::CoreError::Protocol("CDP page translation detached".into()).into()); }
                    }
                }
                outbound = session.next_session_event(&mut client, timeout) => {
                    match outbound {
                        Ok(InspectorSessionEvent::Closed) => {
                            let flush = Budget::new(CDP_PAGE_CLEANUP_TIMEOUT, "CDP page native closure flush")?;
                            flush.drive(Box::pin(async {
                                if let Some(message) = js_adapter.as_mut().and_then(JsContextCdpAdapter::context_destroyed) {
                                    cdp_browser::validate_routed_message(&message)?;
                                    sender.send(Message::Text(message.to_string())).await?;
                                }
                                sender.send(Message::Close(None)).await?;
                                Ok(())
                            }), std::future::pending::<std::io::Result<()>>()).await?;
                            break;
                        }
                        Ok(InspectorSessionEvent::Message(message)) => {
                            if let Some(message) = session.bridge_message(&message)? {
                                let incoming = if let Some(adapter) = &mut js_adapter {
                                    adapter.incoming(message)
                                } else { vec![message] };
                                for message in incoming {
                                    if let Some(adapter) = &mut page_adapter {
                                        let translated = adapter.incoming(message);
                                        for wire in translated.wire { session.send_bridge_message(&mut client, &wire).await?; }
                                        for message in translated.client {
                                            sender.send(Message::Text(diagnostic_cdp_response(message).to_string())).await?;
                                        }
                                        if !adapter.is_usable() { return Err(ios_core::CoreError::Protocol("CDP page translation detached".into()).into()); }
                                    } else { sender.send(Message::Text(diagnostic_cdp_response(message).to_string())).await?; }
                                }
                            }
                        }
                        Err(error) if error.timeout_duration().is_some() && client.is_usable() => {},
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        Ok(())
        } => result,
    };
    if taken_over {
        let _ =
            tokio::time::timeout(CDP_PAGE_CLEANUP_TIMEOUT, sender.send(Message::Close(None))).await;
    }
    let mut owner = super::tasks::session_owner::Session::Inspector {
        session,
        attached: true,
    };
    let cleanup =
        super::tasks::session_owner::cleanup(&mut client, &mut owner, CDP_PAGE_CLEANUP_TIMEOUT)
            .await;
    drop(client);
    if _device.is_some() {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    takeover_guard.unregister().await;
    super::tasks::control::finish(bridge_result, cleanup)
}

enum BrowserPageOutput {
    Message {
        session_id: String,
        message: JsonValue,
    },
    Closed {
        session_id: String,
        // Sent atomically with closure so Runtime destruction cannot be lost
        // behind this child's flat-session detach on a full relay channel.
        final_message: Option<JsonValue>,
    },
}

struct AdmittedPageOutput {
    value: BrowserPageOutput,
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
enum BrowserOutputSender {
    #[cfg(test)]
    Raw(mpsc::Sender<BrowserPageOutput>),
    Admitted {
        sender: mpsc::Sender<AdmittedPageOutput>,
        permits: Arc<Semaphore>,
        closed: Arc<Notify>,
    },
}

impl BrowserOutputSender {
    async fn send(&self, value: BrowserPageOutput) -> Result<()> {
        if let BrowserPageOutput::Message { message, .. } = &value {
            cdp_browser::validate_routed_message(message)?;
        }
        match self {
            #[cfg(test)]
            Self::Raw(sender) => sender.send(value).await.map_err(anyhow::Error::from),
            Self::Admitted {
                sender, permits, ..
            } => {
                let permit = permits.clone().acquire_owned().await?;
                sender
                    .send(AdmittedPageOutput {
                        value,
                        _permit: permit,
                    })
                    .await
                    .map_err(anyhow::Error::from)
            }
        }
    }

    fn notify_closed(&self, value: BrowserPageOutput) {
        #[cfg(not(test))]
        let _ = value;
        match self {
            #[cfg(test)]
            Self::Raw(sender) => {
                let _ = sender.try_send(value);
            }
            Self::Admitted { closed, .. } => closed.notify_one(),
        }
    }
}

struct BrowserPageOutputs {
    receiver: mpsc::Receiver<AdmittedPageOutput>,
    deferred: VecDeque<AdmittedPageOutput>,
}

impl BrowserPageOutputs {
    async fn next(&mut self) -> Option<AdmittedPageOutput> {
        match self.deferred.pop_front() {
            Some(output) => Some(output),
            None => self.receiver.recv().await,
        }
    }

    /// Once a child has joined it cannot append another output. Scan one
    /// bounded snapshot, retaining every other UUID's original order.
    fn drain_session(&mut self, session_id: &str) -> Result<Vec<AdmittedPageOutput>> {
        let mut snapshot = std::mem::take(&mut self.deferred);
        let count = self.receiver.len();
        for _ in 0..count {
            match self.receiver.try_recv() {
                Ok(output) => snapshot.push_back(output),
                Err(_) => break,
            }
        }
        let mut messages = Vec::new();
        for output in snapshot {
            match &output.value {
                BrowserPageOutput::Message {
                    session_id: source, ..
                } if source == session_id => messages.push(output),
                BrowserPageOutput::Closed {
                    session_id: source, ..
                } if source == session_id => {}
                _ => {
                    if self.deferred.len() >= CDP_PAGE_CHANNEL {
                        return Err(anyhow!("CDP deferred output count limit"));
                    }
                    self.deferred.push_back(output);
                }
            }
        }
        Ok(messages)
    }
}

#[derive(Clone, Copy)]
struct RetireReason {
    discovery_closed: bool,
    notify: bool,
}

async fn cdp_browser_ws(
    ws: WebSocketUpgrade,
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
    Path(browser_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    if browser_id != "ios-cli" {
        return Err(AppError::bad_request("unknown CDP browser endpoint"));
    }
    Ok(ws
        .max_frame_size(MAX_CDP_CLIENT_MESSAGE_BYTES)
        .max_message_size(MAX_CDP_CLIENT_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            if let Err(error) = handle_cdp_browser_socket(socket, &state, principal.revoked()).await
            {
                let _ = crate::output::write_error_line(format_args!(
                    "cdp browser bridge closed with error: {}",
                    crate::output::error_message(&error)
                ));
            }
        }))
}

struct TargetPageMux {
    owner_session_id: String,
    next_wire_id: u64,
    pending: HashMap<u64, (String, JsonValue)>,
    internal_create: HashMap<u64, (JsonValue, HashSet<String>)>,
    internal_discard: HashSet<u64>,
}

impl TargetPageMux {
    fn new(owner_session_id: String) -> Self {
        Self {
            owner_session_id,
            next_wire_id: 1,
            pending: HashMap::new(),
            internal_create: HashMap::new(),
            internal_discard: HashSet::new(),
        }
    }

    fn alloc_wire_id(&mut self) -> Option<u64> {
        if self.next_wire_id > i64::MAX as u64 {
            return None;
        }
        let id = self.next_wire_id;
        self.next_wire_id += 1;
        Some(id)
    }

    fn drop_session_pending(&mut self, session_id: &str) {
        self.pending.retain(|_, (owner, _)| owner != session_id);
    }
}

enum PollingTargetOp {
    Create {
        request: JsonValue,
        before: HashSet<String>,
        deadline: tokio::time::Instant,
        next_poll: tokio::time::Instant,
    },
    Close {
        request: JsonValue,
        target_id: String,
        deadline: tokio::time::Instant,
        next_poll: tokio::time::Instant,
    },
}

struct AutoAttachOutcome {
    target_id: String,
    owner_session_id: String,
    result: Result<BrowserPageSession>,
}

struct AutoAttachTracker {
    in_flight: HashSet<String>,
    failed_until: HashMap<String, tokio::time::Instant>,
    tasks: tokio::task::JoinSet<AutoAttachOutcome>,
}

impl AutoAttachTracker {
    fn new() -> Self {
        Self {
            in_flight: HashSet::new(),
            failed_until: HashMap::new(),
            tasks: tokio::task::JoinSet::new(),
        }
    }

    fn should_skip(&self, target_id: &str, now: tokio::time::Instant) -> bool {
        self.in_flight.contains(target_id)
            || self
                .failed_until
                .get(target_id)
                .is_some_and(|until| *until > now)
    }

    fn record_failure(&mut self, target_id: &str, now: tokio::time::Instant) {
        self.in_flight.remove(target_id);
        self.failed_until
            .insert(target_id.to_string(), now + ATTACH_RETRY_COOLDOWN);
    }

    fn record_success(&mut self, target_id: &str) {
        self.in_flight.remove(target_id);
        self.failed_until.remove(target_id);
    }

    fn forget_target(&mut self, target_id: &str) {
        self.failed_until.remove(target_id);
    }
}

fn earliest_target_op_poll(ops: &[PollingTargetOp]) -> Option<tokio::time::Instant> {
    ops.iter()
        .map(|op| match op {
            PollingTargetOp::Create { next_poll, .. }
            | PollingTargetOp::Close { next_poll, .. } => *next_poll,
        })
        .min()
}

fn route_page_output_message(
    owner_id: &str,
    mut message: JsonValue,
    owner_to_target: &HashMap<String, String>,
    target_mux: &mut HashMap<String, TargetPageMux>,
    state: &BrowserCdpState,
) -> (Vec<JsonValue>, Option<PollingTargetOp>) {
    let Some(target_id) = owner_to_target.get(owner_id) else {
        return (Vec::new(), None);
    };
    let Some(mux) = target_mux.get_mut(target_id) else {
        return (Vec::new(), None);
    };
    if let Some(wire_id) = message.get("id").and_then(JsonValue::as_u64) {
        if let Some((request, before)) = mux.internal_create.remove(&wire_id) {
            let opened = message.get("error").is_none()
                && message.pointer("/result/wasThrown") != Some(&json!(true))
                && message.pointer("/result/result/value") == Some(&json!(true));
            if !opened {
                return (
                    vec![cdp_browser::error(
                        &request,
                        -32000,
                        "Cannot create target: Safari blocked the popup or window.open returned null (check Settings > Safari > Block Pop-ups)",
                    )],
                    None,
                );
            }
            let now = tokio::time::Instant::now();
            return (
                Vec::new(),
                Some(PollingTargetOp::Create {
                    request,
                    before,
                    deadline: now + NEW_TARGET_TIMEOUT,
                    next_poll: now,
                }),
            );
        }
        if mux.internal_discard.remove(&wire_id) {
            return (Vec::new(), None);
        }
        if let Some((client_session_id, original_id)) = mux.pending.remove(&wire_id) {
            if let Some(object) = message.as_object_mut() {
                object.insert("id".into(), original_id);
            }
            let routed = state
                .page_message(&client_session_id, message)
                .into_iter()
                .collect();
            return (routed, None);
        }
        return (Vec::new(), None);
    }
    let routed = state
        .target_sessions_for(target_id)
        .iter()
        .filter_map(|client_session_id| state.page_message(client_session_id, message.clone()))
        .collect();
    (routed, None)
}

async fn handle_cdp_browser_socket(
    socket: WebSocket,
    server: &ServerState,
    stop: impl std::future::Future<Output = ()> + Send,
) -> Result<()> {
    tokio::pin!(stop);
    let (mut sender, mut receiver) = socket.split();
    let mut state = BrowserCdpState::new("ios-cli");
    let initial = tokio::select! {
        biased;
        _ = &mut stop => return Err(anyhow::Error::new(ios_core::OperationCancelled::new())
            .context("webinspector CDP browser cancelled")),
        result = load_open_pages(server) => result?,
    };
    state.refresh(&initial);
    let (page_output_tx, page_output_rx) = mpsc::channel(CDP_PAGE_CHANNEL);
    let page_closed = Arc::new(Notify::new());
    let page_output_tx = BrowserOutputSender::Admitted {
        sender: page_output_tx,
        permits: Arc::new(Semaphore::new(CDP_PAGE_CHANNEL)),
        closed: page_closed.clone(),
    };
    let mut page_outputs = BrowserPageOutputs {
        receiver: page_output_rx,
        deferred: VecDeque::new(),
    };
    let mut sessions: HashMap<String, BrowserPageSession> = HashMap::new();
    let mut target_mux: HashMap<String, TargetPageMux> = HashMap::new();
    let mut owner_to_target: HashMap<String, String> = HashMap::new();
    let mut auto_attach = AutoAttachTracker::new();
    let mut polling_ops: Vec<PollingTargetOp> = Vec::new();
    // Removed children remain owned outside active work, even if revocation
    // interrupts a borrowed cleanup while joins or native expiry are pending.
    let mut retiring = BrowserPageCleanup::new(Vec::new(), CDP_PAGE_CLEANUP_TIMEOUT);
    let mut poll = tokio::time::interval(CDP_TARGET_POLL);
    poll.tick().await;
    let result = tokio::select! {
        biased;
        _ = &mut stop => Err(anyhow::Error::new(ios_core::OperationCancelled::new())
            .context("webinspector CDP browser cancelled")),
        result = async {
        loop {
            tokio::task::yield_now().await;
            let next_op_poll = earliest_target_op_poll(&polling_ops);
            tokio::select! {
                biased;
                inbound = receiver.next() => {
                    match inbound {
                        Some(Ok(Message::Text(text))) => {
                            let request: JsonValue = match serde_json::from_str(text.as_ref()) {
                                Ok(request) => request,
                                Err(_) => {
                                    sender.send(Message::Text(json!({"error": {"code": -32700, "message": "Parse error"}}).to_string())).await?;
                                    continue;
                                }
                            };
                            let method = request
                                .get("method")
                                .and_then(JsonValue::as_str)
                                .map(str::to_owned);
                            let request_session = request
                                .get("sessionId")
                                .and_then(JsonValue::as_str);
                            let is_browser_level = state.is_browser_or_root_session(request_session);
                            if is_browser_level && matches!(method.as_deref(), Some("Target.getTargets" | "Target.attachToTarget")) {
                                match load_browser_discovery(server).await {
                                    Ok(discovery) => {
                                        let previous_targets: HashSet<String> = state.target_ids().into_iter().collect();
                                        let refresh = state.refresh_observed(&discovery.pages, &discovery.knowledge);
                                        for id in refresh.removed_sessions {
                                            retire_cdp_browser_page(&id, RetireReason { discovery_closed: true, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                                        }
                                        for prev in previous_targets {
                                            if !state.is_target_known(&prev) {
                                                auto_attach.forget_target(&prev);
                                            }
                                        }
                                        send_cdp_messages(&mut sender, refresh.messages).await?;
                                        if state.auto_attach() {
                                            spawn_auto_attach_cdp_pages(server, &state, &target_mux, &page_output_tx, &mut auto_attach);
                                        }
                                    }
                                    Err(_) => {
                                        send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Target discovery failed")]).await?;
                                        continue;
                                    }
                                }
                            }
                            if is_browser_level && method.as_deref() == Some("Target.createTarget") {
                                if request.get("id").is_none() {
                                    continue;
                                }
                                let url = request
                                    .pointer("/params/url")
                                    .and_then(JsonValue::as_str)
                                    .filter(|u| !u.is_empty())
                                    .unwrap_or("about:blank");
                                if let Ok(discovery) = load_browser_discovery(server).await {
                                    let refresh = state.refresh_observed(&discovery.pages, &discovery.knowledge);
                                    for id in refresh.removed_sessions {
                                        retire_cdp_browser_page(&id, RetireReason { discovery_closed: true, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                                    }
                                    send_cdp_messages(&mut sender, refresh.messages).await?;
                                }
                                let before: HashSet<String> = state.target_ids().into_iter().collect();
                                let Some(opener_target) = state.attached_page_target() else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Cannot create target: no attached page is open; attach to a Safari page first")]).await?;
                                    continue;
                                };
                                let Some(mux) = target_mux.get_mut(&opener_target) else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Cannot create target: no attached page is open; attach to a Safari page first")]).await?;
                                    continue;
                                };
                                let Some(wire_id) = mux.alloc_wire_id() else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "CDP wire id budget exceeded")]).await?;
                                    continue;
                                };
                                let eval_msg = cdp_browser::build_create_target_eval_request(wire_id, url);
                                let Some(page) = sessions.get(&mux.owner_session_id) else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Cannot create target: opener page session unavailable")]).await?;
                                    continue;
                                };
                                if page.sender.send(eval_msg).await.is_err() {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Cannot create target: failed sending window.open to opener page")]).await?;
                                    continue;
                                }
                                mux.internal_create.insert(wire_id, (request, before));
                                continue;
                            }
                            if is_browser_level && method.as_deref() == Some("Target.closeTarget") {
                                if request.get("id").is_none() {
                                    continue;
                                }
                                let Some(target_id) = request
                                    .pointer("/params/targetId")
                                    .and_then(JsonValue::as_str)
                                    .map(str::to_owned)
                                else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32602, "targetId must be a string")]).await?;
                                    continue;
                                };
                                let Some(mux) = target_mux.get_mut(&target_id) else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Cannot close target: only a tab the client is attached to can be closed")]).await?;
                                    continue;
                                };
                                let Some(wire_id) = mux.alloc_wire_id() else {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "CDP wire id budget exceeded")]).await?;
                                    continue;
                                };
                                let eval_msg = cdp_browser::build_close_target_eval_request(wire_id);
                                if let Some(page) = sessions.get(&mux.owner_session_id) {
                                    if page.sender.send(eval_msg).await.is_ok() {
                                        mux.internal_discard.insert(wire_id);
                                    }
                                }
                                let now = tokio::time::Instant::now();
                                polling_ops.push(PollingTargetOp::Close {
                                    request,
                                    target_id,
                                    deadline: now + CLOSE_TARGET_TIMEOUT,
                                    next_poll: now + TARGET_OP_POLL_INTERVAL,
                                });
                                continue;
                            }
                            let is_set_auto_attach = is_browser_level && method.as_deref() == Some("Target.setAutoAttach");
                            let action = state.handle(request);
                            match action {
                                BrowserCdpAction::Send(messages) => {
                                    send_cdp_messages(&mut sender, messages).await?;
                                    if is_set_auto_attach && state.auto_attach() {
                                        spawn_auto_attach_cdp_pages(server, &state, &target_mux, &page_output_tx, &mut auto_attach);
                                    }
                                }
                                BrowserCdpAction::Attach { request, target_id } => {
                                    if target_mux.contains_key(&target_id) {
                                        let id = state.register_attachment_for_request(&target_id, &request).expect("known target");
                                        let mut messages = Vec::new();
                                        if let Some(event) = state.attached_event(&id) {
                                            messages.push(event);
                                        }
                                        messages.push(cdp_browser::reply(&request, json!({"sessionId": id})));
                                        send_cdp_messages(&mut sender, messages).await?;
                                    } else {
                                        let id = state.register_attachment_for_request(&target_id, &request).expect("known target");
                                        let identity = state.native_page_for_target(&target_id);
                                        match open_cdp_browser_page_at(server, &target_id, &id, page_output_tx.clone(), identity).await {
                                            Ok(page) => {
                                                sessions.insert(id.clone(), page);
                                                owner_to_target.insert(id.clone(), target_id.clone());
                                                target_mux.insert(target_id.clone(), TargetPageMux::new(id.clone()));
                                                auto_attach.record_success(&target_id);
                                                let mut messages = Vec::new();
                                                if let Some(event) = state.attached_event(&id) {
                                                    messages.push(event);
                                                }
                                                messages.push(cdp_browser::reply(&request, json!({"sessionId": id})));
                                                send_cdp_messages(&mut sender, messages).await?;
                                            }
                                            Err(_) => {
                                                state.detach(&id, false);
                                                send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32000, "Cannot attach to target")]).await?;
                                            }
                                        }
                                    }
                                }
                                BrowserCdpAction::Detach { request, session_id } => {
                                    retire_cdp_browser_page(&session_id, RetireReason { discovery_closed: false, notify: false }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                                    send_cdp_messages(&mut sender, vec![cdp_browser::reply(&request, json!({}))]).await?;
                                }
                                BrowserCdpAction::Forward { session_id, mut message } => {
                                    let Some(target_id) = state.target_for_session(&session_id).map(str::to_owned) else {
                                        continue;
                                    };
                                    let Some(mux) = target_mux.get_mut(&target_id) else {
                                        continue;
                                    };
                                    if let Some(original_id) = message.get("id").cloned() {
                                        let Some(wire_id) = mux.alloc_wire_id() else {
                                            continue;
                                        };
                                        mux.pending.insert(wire_id, (session_id.clone(), original_id));
                                        if let Some(obj) = message.as_object_mut() {
                                            obj.insert("id".into(), json!(wire_id));
                                        }
                                    }
                                    let owner_id = mux.owner_session_id.clone();
                                    if let Some(page) = sessions.get(&owner_id) {
                                        if page.sender.send(message).await.is_err() {
                                            let target_sessions = state.target_sessions_for(&target_id).to_vec();
                                            for sid in target_sessions {
                                                retire_cdp_browser_page(&sid, RetireReason { discovery_closed: false, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                                            }
                                        }
                                    }
                                }
                                BrowserCdpAction::NonFlatForward { request, session_id, mut message } => {
                                    let target_id = state.target_for_session(&session_id).map(str::to_owned);
                                    let forwarded = if let Some(target_id) = target_id {
                                        if let Some(mux) = target_mux.get_mut(&target_id) {
                                            let wire_id = if let Some(original_id) = message.get("id").cloned() {
                                                match mux.alloc_wire_id() {
                                                    Some(id) => {
                                                        mux.pending.insert(id, (session_id.clone(), original_id));
                                                        if let Some(obj) = message.as_object_mut() {
                                                            obj.insert("id".into(), json!(id));
                                                        }
                                                        Some(id)
                                                    }
                                                    None => None,
                                                }
                                            } else {
                                                None
                                            };
                                            Some((mux.owner_session_id.clone(), target_id, wire_id))
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };
                                    if let Some((owner_id, target_id, wire_id)) = forwarded {
                                        if let Some(page) = sessions.get(&owner_id) {
                                            let queued = tokio::time::timeout(CDP_PAGE_CLEANUP_TIMEOUT, page.sender.send(message)).await;
                                            let response = match queued {
                                                Ok(Ok(())) => cdp_browser::reply(&request, json!({})),
                                                _ => {
                                                    if let (Some(wire_id), Some(mux)) = (wire_id, target_mux.get_mut(&target_id)) {
                                                        mux.pending.remove(&wire_id);
                                                    }
                                                    cdp_browser::error(&request, -32001, "Nonflat session relay unavailable")
                                                }
                                            };
                                            send_cdp_messages(&mut sender, vec![response]).await?;
                                        } else {
                                            if let (Some(wire_id), Some(mux)) = (wire_id, target_mux.get_mut(&target_id)) {
                                                mux.pending.remove(&wire_id);
                                            }
                                            send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32001, "Session with given id not found")]).await?;
                                        }
                                    } else {
                                        send_cdp_messages(&mut sender, vec![cdp_browser::error(&request, -32001, "Session with given id not found")]).await?;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {},
                        Some(Err(error)) => return Err(error.into()),
                    }
                }
                attached = auto_attach.tasks.join_next(), if !auto_attach.tasks.is_empty() => {
                    if let Some(Ok(outcome)) = attached {
                        match outcome.result {
                            Ok(page) => {
                                auto_attach.record_success(&outcome.target_id);
                                if !state.auto_attach() || !state.is_target_known(&outcome.target_id) || target_mux.contains_key(&outcome.target_id) {
                                    report_cleanup(browser_tasks::stop_browser_pages(vec![page], CDP_PAGE_CLEANUP_TIMEOUT).await);
                                } else if let Some(session_id) = state.register_attachment(&outcome.target_id) {
                                    sessions.insert(outcome.owner_session_id.clone(), page);
                                    owner_to_target.insert(outcome.owner_session_id.clone(), outcome.target_id.clone());
                                    target_mux.insert(outcome.target_id, TargetPageMux::new(outcome.owner_session_id));
                                    if let Some(event) = state.attached_event(&session_id) {
                                        send_cdp_messages(&mut sender, vec![event]).await?;
                                    }
                                } else {
                                    report_cleanup(browser_tasks::stop_browser_pages(vec![page], CDP_PAGE_CLEANUP_TIMEOUT).await);
                                }
                            }
                            Err(_) => {
                                auto_attach.record_failure(&outcome.target_id, tokio::time::Instant::now());
                            }
                        }
                    }
                }
                output = page_outputs.next() => {
                    let output = output.map(|AdmittedPageOutput { value, _permit }| (value, _permit));
                    let (value, _permit) = match output { Some(output) => output, None => break };
                    match value {
                        BrowserPageOutput::Message {session_id: owner_id, message} => {
                            let (messages, maybe_op) = route_page_output_message(&owner_id, message, &owner_to_target, &mut target_mux, &state);
                            if !messages.is_empty() {
                                send_cdp_messages(&mut sender, messages).await?;
                            }
                            if let Some(op) = maybe_op {
                                polling_ops.push(op);
                            }
                        }
                        BrowserPageOutput::Closed {session_id: owner_id, final_message} => {
                            if let Some(page) = sessions.get(&owner_id) {
                                page.outcome.lock().unwrap_or_else(|poison| poison.into_inner()).final_message(final_message);
                            }
                            let target_sessions = owner_to_target
                                .get(&owner_id)
                                .map(|target_id| state.target_sessions_for(target_id).to_vec())
                                .unwrap_or_default();
                            for session_id in target_sessions {
                                retire_cdp_browser_page(&session_id, RetireReason { discovery_closed: false, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                            }
                        }
                    }
                }
                _ = page_closed.notified() => {
                    let closed_owners: Vec<_> = sessions.iter().filter(|(_, page)| page.outcome.lock().unwrap_or_else(|poison| poison.into_inner()).is_terminal()).map(|(id, _)| id.clone()).collect();
                    for owner_id in closed_owners {
                        let target_sessions = owner_to_target
                            .get(&owner_id)
                            .map(|target_id| state.target_sessions_for(target_id).to_vec())
                            .unwrap_or_default();
                        for session_id in target_sessions {
                            retire_cdp_browser_page(&session_id, RetireReason { discovery_closed: false, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                        }
                    }
                }
                _ = async {
                    match next_op_poll {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Ok(discovery) = load_browser_discovery(server).await {
                        let refresh = state.refresh_observed(&discovery.pages, &discovery.knowledge);
                        for id in refresh.removed_sessions {
                            retire_cdp_browser_page(&id, RetireReason { discovery_closed: true, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                        }
                        send_cdp_messages(&mut sender, refresh.messages).await?;
                    }
                    let now = tokio::time::Instant::now();
                    let current_ids: Vec<String> = state.target_ids();
                    let mut remaining_ops = Vec::with_capacity(polling_ops.len());
                    for mut op in polling_ops.drain(..) {
                        match &mut op {
                            PollingTargetOp::Create { request, before, deadline, next_poll } => {
                                if let Some(opened) = current_ids.iter().find(|id| !before.contains(*id)) {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::reply(request, json!({"targetId": opened}))]).await?;
                                } else if now >= *deadline {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(request, -32000, "Cannot create target: the device did not list the new tab in time")]).await?;
                                } else {
                                    *next_poll = now + TARGET_OP_POLL_INTERVAL;
                                    remaining_ops.push(op);
                                }
                            }
                            PollingTargetOp::Close { request, target_id, deadline, next_poll } => {
                                if !state.is_target_known(target_id) {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::reply(request, json!({"success": true}))]).await?;
                                } else if now >= *deadline {
                                    send_cdp_messages(&mut sender, vec![cdp_browser::error(request, -32000, "Cannot close target: Safari only lets a tab that a script opened be closed")]).await?;
                                } else {
                                    *next_poll = now + TARGET_OP_POLL_INTERVAL;
                                    remaining_ops.push(op);
                                }
                            }
                        }
                    }
                    polling_ops = remaining_ops;
                    if state.auto_attach() {
                        spawn_auto_attach_cdp_pages(server, &state, &target_mux, &page_output_tx, &mut auto_attach);
                    }
                }
                _ = poll.tick() => {
                    if let Ok(discovery) = load_browser_discovery(server).await {
                        let previous_targets: HashSet<String> = state.target_ids().into_iter().collect();
                        let refresh = state.refresh_observed(&discovery.pages, &discovery.knowledge);
                        for id in refresh.removed_sessions {
                            retire_cdp_browser_page(&id, RetireReason { discovery_closed: true, notify: true }, &mut sessions, &mut target_mux, &mut owner_to_target, &mut retiring, &mut state, &mut sender, &mut page_outputs, &mut polling_ops).await?;
                        }
                        for prev in previous_targets {
                            if !state.is_target_known(&prev) {
                                auto_attach.forget_target(&prev);
                            }
                        }
                        send_cdp_messages(&mut sender, refresh.messages).await?;
                        if state.auto_attach() {
                            spawn_auto_attach_cdp_pages(server, &state, &target_mux, &page_output_tx, &mut auto_attach);
                        }
                    }
                }
            }
        }
        Ok(())
        } => result,
    };
    auto_attach.tasks.abort_all();
    let (mut pages, issued) = retiring.into_remaining();
    while let Some(joined) = auto_attach.tasks.join_next().await {
        if let Ok(AutoAttachOutcome {
            result: Ok(page), ..
        }) = joined
        {
            pages.push(page);
        }
    }
    pages.extend(sessions.into_values());
    let cleanup = super::tasks::control::finish(
        issued,
        stop_browser_pages(pages, CDP_PAGE_CLEANUP_TIMEOUT).await,
    );
    super::tasks::control::finish(result, cleanup)
}

/// Retain the exact UUID route until its original child joins and any positively
/// observed native destruction is flushed. When multiple CDP sessions share a
/// target, the underlying WebKit socket stays alive until the last session detaches.
#[allow(clippy::too_many_arguments)]
async fn retire_cdp_browser_page(
    session_id: &str,
    reason: RetireReason,
    sessions: &mut HashMap<String, BrowserPageSession>,
    target_mux: &mut HashMap<String, TargetPageMux>,
    owner_to_target: &mut HashMap<String, String>,
    retiring: &mut BrowserPageCleanup,
    state: &mut BrowserCdpState,
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    outputs: &mut BrowserPageOutputs,
    polling_ops: &mut Vec<PollingTargetOp>,
) -> Result<()> {
    let Some(target_id) = state.target_for_session(session_id).map(str::to_owned) else {
        return Ok(());
    };
    let still_has_other_session = state
        .target_sessions_for(&target_id)
        .iter()
        .any(|id| id != session_id);
    if still_has_other_session {
        if let Some(mux) = target_mux.get_mut(&target_id) {
            mux.drop_session_pending(session_id);
        }
        send_cdp_messages(sender, state.detach(session_id, reason.notify)).await?;
        return Ok(());
    }
    let Some(mux) = target_mux.remove(&target_id) else {
        send_cdp_messages(sender, state.detach(session_id, reason.notify)).await?;
        return Ok(());
    };
    let owner_id = mux.owner_session_id;
    owner_to_target.remove(&owner_id);
    for (_, (request, _)) in mux.internal_create {
        send_cdp_messages(
            sender,
            vec![cdp_browser::error(
                &request,
                -32000,
                "Cannot create target: opener page detached before window.open completed",
            )],
        )
        .await?;
    }
    if let Some(page) = sessions.remove(&owner_id) {
        let flush = Budget::new(
            CDP_PAGE_CLEANUP_TIMEOUT,
            "CDP child join and final context flush",
        )?;
        let outcome = page.outcome.clone();
        if reason.discovery_closed {
            outcome
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .observe_discovery_closed();
        }
        retiring.push_with_budget(page, flush);
        report_cleanup(retiring.stop().await);
        let messages = outputs.drain_session(&owner_id)?;
        let final_message = outcome
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take_final_message();
        flush
            .drive(
                Box::pin(async {
                    for output in messages {
                        let AdmittedPageOutput { value, _permit } = output;
                        let BrowserPageOutput::Message { mut message, .. } = value else {
                            continue;
                        };
                        if let Some(wire_id) = message.get("id").and_then(JsonValue::as_u64) {
                            if let Some((client_session_id, original_id)) =
                                mux.pending.get(&wire_id)
                            {
                                if client_session_id == session_id {
                                    if let Some(obj) = message.as_object_mut() {
                                        obj.insert("id".into(), original_id.clone());
                                    }
                                    if let Some(message) = state.page_message(session_id, message) {
                                        cdp_browser::validate_routed_message(&message)?;
                                        sender.send(Message::Text(message.to_string())).await?;
                                    }
                                }
                            }
                        } else if let Some(message) = state.page_message(session_id, message) {
                            cdp_browser::validate_routed_message(&message)?;
                            sender.send(Message::Text(message.to_string())).await?;
                        }
                    }
                    if let Some(message) =
                        final_message.and_then(|message| state.page_message(session_id, message))
                    {
                        cdp_browser::validate_routed_message(&message)?;
                        sender.send(Message::Text(message.to_string())).await?;
                    }
                    send_cdp_messages(sender, state.detach(session_id, reason.notify)).await?;
                    Ok(())
                }),
                std::future::pending::<std::io::Result<()>>(),
            )
            .await?;
        let _ = polling_ops;
        return Ok(());
    }
    send_cdp_messages(sender, state.detach(session_id, reason.notify)).await?;
    Ok(())
}

async fn send_cdp_messages(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    messages: Vec<JsonValue>,
) -> Result<()> {
    for message in messages {
        ios_core::webinspector::cdp_browser::validate_routed_message(&message)?;
        sender.send(Message::Text(message.to_string())).await?;
    }
    Ok(())
}

fn spawn_auto_attach_cdp_pages(
    server: &ServerState,
    state: &BrowserCdpState,
    target_mux: &HashMap<String, TargetPageMux>,
    output: &BrowserOutputSender,
    tracker: &mut AutoAttachTracker,
) {
    let now = tokio::time::Instant::now();
    for target_id in state.unattached_targets() {
        if target_mux.contains_key(&target_id) || tracker.should_skip(&target_id, now) {
            continue;
        }
        let owner_session_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let native_page = state.native_page_for_target(&target_id);
        let server = server.clone();
        let output = output.clone();
        let attach_timeout = server.timeout.min(AUTO_ATTACH_GRACE);
        tracker.in_flight.insert(target_id.clone());
        tracker.tasks.spawn(async move {
            let result = open_cdp_browser_page_at_with_timeout(
                &server,
                &target_id,
                &owner_session_id,
                output,
                native_page,
                attach_timeout,
            )
            .await;
            AutoAttachOutcome {
                target_id,
                owner_session_id,
                result,
            }
        });
    }
}

#[cfg(test)]
async fn open_cdp_browser_page(
    server: &ServerState,
    target_id: &str,
    cdp_session_id: &str,
    output: mpsc::Sender<BrowserPageOutput>,
) -> Result<BrowserPageSession> {
    open_cdp_browser_page_at(
        server,
        target_id,
        cdp_session_id,
        BrowserOutputSender::Raw(output),
        None,
    )
    .await
}

async fn open_cdp_browser_page_at(
    server: &ServerState,
    target_id: &str,
    cdp_session_id: &str,
    output: BrowserOutputSender,
    native_page: Option<(String, u64)>,
) -> Result<BrowserPageSession> {
    open_cdp_browser_page_at_with_timeout(
        server,
        target_id,
        cdp_session_id,
        output,
        native_page,
        server.timeout,
    )
    .await
}

async fn open_cdp_browser_page_at_with_timeout(
    server: &ServerState,
    target_id: &str,
    cdp_session_id: &str,
    output: BrowserOutputSender,
    native_page: Option<(String, u64)>,
    setup_timeout: Duration,
) -> Result<BrowserPageSession> {
    let budget = Budget::new(setup_timeout, "CDP browser page setup")?;
    let (guard, device, mut client, mut inspector, mut js_adapter) = budget
        .drive(
            Box::pin(async {
                let guard = lock_cdp_page(target_id, budget.remaining()?).await?;
                let InspectorConnection { device, stream } = server
                    .source
                    .connect(&server.udid, budget.remaining()?)
                    .await?;
                let mut client = WebInspectorClient::new(stream);
                if device.is_some() {
                    client.set_send_trailing_blank_frame(true);
                }
                let remaining = budget.cap(&mut client)?;
                client.start_preserving_errors(remaining).await?;
                let (application_id, page) =
                    discover_cdp_page_at(&mut client, target_id, budget, native_page.as_ref())
                        .await?;
                let mut inspector = InspectorSession::new(application_id, page.id);
                let console_rewrite = server.console_rewrite;
                let js_adapter = (page.page_type == WirType::JavaScript).then(|| {
                    let mut adapter = JsContextCdpAdapter::default();
                    adapter.set_console_rewrite(console_rewrite);
                    adapter
                });
                let remaining = budget.cap(&mut client)?;
                inspector
                    .attach_unpaused(
                        &mut client,
                        page.page_type != WirType::JavaScript,
                        remaining,
                    )
                    .await?;
                client.set_operation_timeout(None);
                Ok((guard, device, client, inspector, js_adapter))
            }),
            std::future::pending::<std::io::Result<()>>(),
        )
        .await?;
    let (input, mut receiver) = mpsc::channel(CDP_PAGE_CHANNEL);
    let (cancel, mut cancellation) = watch::channel(false);
    let timeout = server.timeout;
    let console_rewrite = server.console_rewrite;
    let cdp_session_id = cdp_session_id.to_string();
    let page_target_id = target_id.to_string();
    let outcome = browser_tasks::outcome();
    let task_outcome = outcome.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        let _device = device;
        let mut page_adapter = js_adapter.is_none().then(|| {
            let mut adapter = PageCdpAdapter::with_target_id(timeout, page_target_id);
            adapter.set_console_rewrite(console_rewrite);
            adapter
        });
        let client_in_progress = client.in_progress_handle();
        let stop = async {
            loop {
                if *cancellation.borrow() {
                    return;
                }
                if cancellation.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::pin!(stop);
        let mut final_message = None;
        let mut native_closed = false;
        let primary = tokio::select! {
            biased;
            _ = &mut stop => Ok(()),
            result = async {
        loop {
            tokio::task::yield_now().await;
            let translation_deadline = page_adapter.as_ref().and_then(PageCdpAdapter::next_deadline);
            tokio::select! {
                biased;
                inbound = std::future::poll_fn(|cx| {
                    if client_in_progress.load(std::sync::atomic::Ordering::Acquire) {
                        std::task::Poll::Pending
                    } else {
                        receiver.poll_recv(cx)
                    }
                }) => {
                    match inbound {
                        Some(message) => {
                            if let Some(error) = cdp_browser::unverified_page_error(&message) {
                                output.send(BrowserPageOutput::Message { session_id: cdp_session_id.clone(), message: error }).await?;
                                continue;
                            }
                            if let Some(error) = js_adapter.as_ref().and_then(|adapter| adapter.invalid_context_response(&message)) {
                                output.send(BrowserPageOutput::Message { session_id: cdp_session_id.clone(), message: error }).await?;
                                continue;
                            }
                            let messages = if let Some(adapter) = &mut js_adapter {
                                adapter.outgoing(message)
                            } else { vec![message] };
                            for message in messages {
                                if let Some(adapter) = &mut page_adapter {
                                    let translated = adapter.outgoing(message);
                                    for message in translated.client {
                                        output.send(BrowserPageOutput::Message { session_id: cdp_session_id.clone(), message }).await?;
                                    }
                                    for wire in translated.wire { inspector.send_bridge_message(&mut client, &wire).await?; }
                                    if !adapter.is_usable() { return Err(ios_core::CoreError::Protocol("CDP page translation detached".into()).into()); }
                                } else { inspector.send_bridge_message(&mut client, &message).await?; }
                            }
                        }
                        None => break,
                    }
                }
                expired = async {
                    match translation_deadline {
                        Some(at) => tokio::time::timeout_at(at.into(), std::future::pending::<()>()).await.unwrap_err(),
                        None => std::future::pending::<tokio::time::error::Elapsed>().await,
                    }
                } => {
                    if !client.is_usable() { return Err(anyhow::Error::new(expired).context("CDP browser translated command deadline expired during native IO")); }
                    if let Some(adapter) = &mut page_adapter {
                        for message in adapter.expired() {
                            output.send(BrowserPageOutput::Message { session_id: cdp_session_id.clone(), message }).await?;
                        }
                        if !adapter.is_usable() { return Err(ios_core::CoreError::Protocol("CDP page translation detached".into()).into()); }
                    }
                }
                outbound = inspector.next_session_event(&mut client, timeout) => {
                    match outbound {
                        Ok(InspectorSessionEvent::Closed) => {
                            native_closed = true;
                            final_message = js_adapter.as_mut().and_then(JsContextCdpAdapter::context_destroyed);
                            break;
                        }
                        Ok(InspectorSessionEvent::Message(message)) => {
                            if let Some(message) = inspector.bridge_message(&message)? {
                                // The outer session ID is added by the browser state.
                                let messages = if let Some(adapter) = &mut js_adapter {
                                    adapter.incoming(message)
                                } else { vec![message] };
                                for message in messages {
                                    if let Some(adapter) = &mut page_adapter {
                                        let translated = adapter.incoming(message);
                                        for wire in translated.wire { inspector.send_bridge_message(&mut client, &wire).await?; }
                                        for message in translated.client {
                                            let message = diagnostic_cdp_response(message);
                                            output.send(BrowserPageOutput::Message { session_id: cdp_session_id.clone(), message }).await?;
                                        }
                                        if !adapter.is_usable() { return Err(ios_core::CoreError::Protocol("CDP page translation detached".into()).into()); }
                                    } else {
                                        let created = message["method"] == "Runtime.executionContextCreated";
                                        let message = diagnostic_cdp_response(message);
                                        output.send(BrowserPageOutput::Message { session_id: cdp_session_id.clone(), message }).await?;
                                        if created {
                                            task_outcome.lock().unwrap_or_else(|poison| poison.into_inner()).context_candidate(js_adapter.as_ref().and_then(JsContextCdpAdapter::announced_context_destruction));
                                        }
                                    }
                                }
                            }
                        },
                        Err(error) if error.timeout_duration().is_some() && client.is_usable() => {},
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        Ok(())
            } => result,
        };
        task_outcome
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .final_message(final_message.clone());
        task_outcome
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .primary(primary);
        let mut owner = super::tasks::session_owner::Session::Inspector {
            session: inspector,
            attached: true,
        };
        let cleanup =
            super::tasks::session_owner::cleanup(&mut client, &mut owner, CDP_PAGE_CLEANUP_TIMEOUT)
                .await;
        task_outcome
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .cleanup(cleanup);
        drop(client);
        if _device.is_some() {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        task_outcome
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .terminal();
        let terminal = BrowserPageOutput::Closed {
            session_id: cdp_session_id,
            final_message,
        };
        #[cfg(test)]
        if native_closed && matches!(output, BrowserOutputSender::Raw(_)) {
            let relayed =
                tokio::time::timeout(CDP_PAGE_CLEANUP_TIMEOUT, output.send(terminal)).await;
            let relay_cleanup = match relayed {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(error.context("CDP browser closure relay closed")),
                Err(error) => {
                    Err(anyhow::Error::new(error).context("CDP browser closure relay deadline"))
                }
            };
            task_outcome
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .cleanup(relay_cleanup);
        } else {
            // Preserve cancellation/EOF's best-effort terminal notification:
            // a full parent queue must not extend the original child join.
            output.notify_closed(terminal);
        }
        #[cfg(not(test))]
        {
            let _ = native_closed;
            output.notify_closed(terminal);
        }
    });
    Ok(BrowserPageSession {
        sender: input,
        cancel,
        task,
        outcome,
    })
}

fn accept_discovery_pages(discovery: BrowserDiscovery) -> Vec<ApplicationPage> {
    discovery.pages
}

async fn load_open_pages(server: &ServerState) -> Result<Vec<ApplicationPage>> {
    let discovery = load_browser_discovery(server).await?;
    Ok(accept_discovery_pages(discovery))
}

struct BrowserDiscovery {
    pages: Vec<ApplicationPage>,
    knowledge: BrowserDiscoveryKnowledge,
    #[allow(dead_code)]
    complete: bool,
}

async fn load_browser_discovery(server: &ServerState) -> Result<BrowserDiscovery> {
    let budget = Budget::new(server.timeout, "CDP discovery")?;
    budget
        .drive(
            Box::pin(async {
                let InspectorConnection { device, stream } = server
                    .source
                    .connect(&server.udid, budget.remaining()?)
                    .await?;
                let mut client = WebInspectorClient::new(stream);
                if device.is_some() {
                    client.set_send_trailing_blank_frame(true);
                }
                let remaining = budget.cap(&mut client)?;
                client.start_preserving_errors(remaining).await?;
                budget.cap(&mut client)?;
                let (pages, observations) = client
                    .open_application_pages_observed(PAGE_DISCOVERY_IDLE)
                    .await
                    .map_err(anyhow::Error::from)?;
                let mut knowledge = BrowserDiscoveryKnowledge::default();
                for observation in observations {
                    match observation {
                        WebInspectorEvent::ConnectedApplications { applications } => {
                            knowledge.connected_applications =
                                Some(applications.into_iter().map(|app| app.id).collect());
                            knowledge.disconnected_applications.retain(|id| {
                                !knowledge
                                    .connected_applications
                                    .as_ref()
                                    .unwrap()
                                    .contains(id)
                            });
                        }
                        WebInspectorEvent::Listing { application_id, .. } => {
                            knowledge.listed_applications.insert(application_id);
                        }
                        WebInspectorEvent::ApplicationDisconnected { application_id } => {
                            knowledge.listed_applications.remove(&application_id);
                            if let Some(apps) = &mut knowledge.connected_applications {
                                apps.remove(&application_id);
                            }
                            knowledge.disconnected_applications.insert(application_id);
                        }
                        WebInspectorEvent::ApplicationConnected { application }
                        | WebInspectorEvent::ApplicationUpdated { application } => {
                            knowledge.disconnected_applications.remove(&application.id);
                            if let Some(apps) = &mut knowledge.connected_applications {
                                apps.insert(application.id);
                            }
                        }
                        _ => {}
                    }
                }
                if knowledge.connected_applications.is_none()
                    && knowledge.listed_applications.is_empty()
                    && knowledge.disconnected_applications.is_empty()
                {
                    return Err(anyhow::Error::new(
                        ios_core::webinspector::WebInspectorError::Protocol(
                            "No complete native discovery observation".into(),
                        ),
                    ));
                }
                Ok(BrowserDiscovery {
                    pages,
                    complete: client.has_complete_application_snapshot(),
                    knowledge,
                })
            }),
            std::future::pending::<std::io::Result<()>>(),
        )
        .await
}

/// A selected target can attach once its exact cached page is admitted. The
/// target listing is not a request for a quiescent snapshot of every page.
async fn discover_cdp_page(
    client: &mut WebInspectorClient<ios_core::device::ServiceStream>,
    page_id: &str,
    budget: Budget,
) -> Result<(String, ios_core::webinspector::Page)> {
    discover_cdp_page_at(client, page_id, budget, None).await
}

async fn discover_cdp_page_at(
    client: &mut WebInspectorClient<ios_core::device::ServiceStream>,
    page_id: &str,
    budget: Budget,
    native_page: Option<&(String, u64)>,
) -> Result<(String, ios_core::webinspector::Page)> {
    budget.cap(client)?;
    client.request_connected_applications().await?;
    loop {
        let remaining = budget.cap(client)?;
        if let Some((application_id, native_page_id)) = native_page {
            if let Some(page) = client
                .page(application_id, *native_page_id)
                .filter(|page| is_inspectable_page_type(&page.page_type))
            {
                return Ok((application_id.clone(), page.clone()));
            }
        } else if let Ok(page) = find_page_by_id(client, page_id) {
            return Ok(page);
        }
        match client
            .next_event_with_timeout(remaining.min(PAGE_DISCOVERY_IDLE))
            .await
        {
            Ok(_) => tokio::task::yield_now().await,
            Err(error) if error.timeout_duration().is_some() && client.is_usable() => {
                budget.cap(client)?;
                client.request_connected_applications().await?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn cdp_target_url(page: &ApplicationPage, target_id: &str) -> String {
    let url = page.page.url.as_deref().unwrap_or("");
    if matches!(page.page.page_type, WirType::JavaScript) && url.is_empty() {
        if !page.application.bundle_identifier.is_empty() {
            return format!(
                "jscontext://{}/{}/{}",
                page.application.bundle_identifier, page.application.pid, page.page.id
            );
        }
        return format!("jscontext://{target_id}");
    }
    url.to_string()
}

fn cdp_target_descriptors(
    pages: &[ApplicationPage],
    host: &str,
    port: u16,
) -> Vec<CdpTargetDescriptor> {
    pages
        .iter()
        .filter(|page| is_inspectable_page_type(&page.page.page_type))
        .map(|page| {
            let id = page_target_id(&page.application.id, &page.page);
            CdpTargetDescriptor {
                description: String::new(),
                title: page.page.title.clone().unwrap_or_default(),
                target_type: if matches!(page.page.page_type, WirType::JavaScript) {
                    "node".to_string()
                } else {
                    "page".to_string()
                },
                url: cdp_target_url(page, &id),
                web_socket_debugger_url: format!("ws://{host}:{port}/devtools/page/{id}"),
                id,
                // This bridge exposes the CDP WebSocket but does not host a
                // DevTools frontend. Do not advertise a URL that clients cannot
                // actually open; the field is optional in the CDP target schema.
                devtools_frontend_url: None,
            }
        })
        .collect()
}

#[cfg(test)]
pub(super) mod lifecycle_tests;

#[cfg(test)]
mod setup_tests;

#[cfg(test)]
mod cleanup_tests;

#[cfg(test)]
mod lease_tests;

#[cfg(test)]
mod browser_task_tests;

#[cfg(test)]
mod browser_lease_tests;

#[cfg(test)]
mod tests {
    use super::super::workflows::find_page_in_snapshot;
    use super::*;
    use ios_core::webinspector::{Application, AutomationAvailability, Page};

    #[tokio::test]
    async fn cdp_websocket_failure_hides_device_error_data_and_keeps_routing() {
        const SECRET: &str = "synthetic-private-key-UDID-token-device-data";
        let raw = json!({"id": 17, "sessionId": "synthetic-session", "error": {
            "code": -32001, "message": SECRET, "data": {"PrivateKey": SECRET}
        }});
        assert!(raw.to_string().contains(SECRET));
        let router = Router::new().route(
            "/synthetic-reply",
            get(move |ws: WebSocketUpgrade| {
                let raw = raw.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        socket
                            .send(Message::Text(diagnostic_cdp_response(raw).to_string()))
                            .await
                            .unwrap();
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let (mut socket, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/synthetic-reply"))
                .await
                .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let raw = frame.into_text().unwrap();
        assert!(!raw.contains(SECRET));
        let reply: JsonValue = serde_json::from_str(&raw).unwrap();
        assert_eq!(reply["id"], 17);
        assert_eq!(reply["sessionId"], "synthetic-session");
        assert_eq!(reply["error"]["code"], -32001);
        assert!(reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("WebInspector protocol request failed: operation error:"));
        assert!(reply["error"].get("data").is_none());
        let result =
            json!({"id": 18, "result": {"value": SECRET, "exceptionDetails": {"text": SECRET}}});
        assert_eq!(diagnostic_cdp_response(result.clone()), result);
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn cdp_target_descriptors_filter_non_inspectable_pages() {
        let pages = vec![
            ApplicationPage {
                application: Application {
                    id: "PID:42".into(),
                    bundle_identifier: "com.apple.mobilesafari".into(),
                    pid: 42,
                    name: "Safari".into(),
                    availability: AutomationAvailability::Available,
                    is_active: true,
                    is_proxy: false,
                    is_ready: true,
                    host_application_identifier: None,
                },
                page: Page {
                    id: 7,
                    listing_key: "page-7".into(),
                    page_type: WirType::WebPage,
                    title: Some("Example".into()),
                    url: Some("https://example.com".into()),
                    automation_is_paired: None,
                    automation_name: None,
                    automation_version: None,
                    automation_session_id: None,
                    automation_connection_id: None,
                },
            },
            ApplicationPage {
                application: Application {
                    id: "PID:42".into(),
                    bundle_identifier: "com.apple.mobilesafari".into(),
                    pid: 42,
                    name: "Safari".into(),
                    availability: AutomationAvailability::Available,
                    is_active: true,
                    is_proxy: false,
                    is_ready: true,
                    host_application_identifier: None,
                },
                page: Page {
                    id: 8,
                    listing_key: "page-8".into(),
                    page_type: WirType::Automation,
                    title: Some("Automation".into()),
                    url: None,
                    automation_is_paired: Some(true),
                    automation_name: Some("Safari".into()),
                    automation_version: Some("1".into()),
                    automation_session_id: Some("S".into()),
                    automation_connection_id: Some("C".into()),
                },
            },
            ApplicationPage {
                application: Application {
                    id: "PID:43".into(),
                    bundle_identifier: "com.example.jscontext".into(),
                    pid: 43,
                    name: "JSContext host".into(),
                    availability: AutomationAvailability::Available,
                    is_active: true,
                    is_proxy: false,
                    is_ready: true,
                    host_application_identifier: None,
                },
                page: Page {
                    id: 1,
                    listing_key: "js-1".into(),
                    page_type: WirType::JavaScript,
                    title: None,
                    url: None,
                    automation_is_paired: None,
                    automation_name: None,
                    automation_version: None,
                    automation_session_id: None,
                    automation_connection_id: None,
                },
            },
        ];
        let descriptors = cdp_target_descriptors(&pages, "127.0.0.1", 9222);
        assert_eq!(descriptors.len(), 2);
        assert_eq!(descriptors[0].id, "PID:42:page-7");
        assert_eq!(
            descriptors[0].web_socket_debugger_url,
            "ws://127.0.0.1:9222/devtools/page/PID:42:page-7"
        );
        assert_eq!(descriptors[0].devtools_frontend_url, None);
        assert_eq!(descriptors[1].id, "PID:43:js-1");
        assert_eq!(descriptors[1].target_type, "node");
        assert_eq!(descriptors[1].devtools_frontend_url, None);

        let json = serde_json::to_value(&descriptors).unwrap();
        assert!(json
            .as_array()
            .unwrap()
            .iter()
            .all(|target| target.get("devtoolsFrontendUrl").is_none()));
    }

    #[test]
    fn qualified_cdp_target_ids_select_duplicate_page_keys_by_application() {
        let application = |id: &str| Application {
            id: id.into(),
            bundle_identifier: format!("com.example.{id}"),
            pid: 42,
            name: id.into(),
            availability: AutomationAvailability::Available,
            is_active: true,
            is_proxy: false,
            is_ready: true,
            host_application_identifier: None,
        };
        let pages = vec![
            ApplicationPage {
                application: application("PID:42"),
                page: Page {
                    id: 1,
                    listing_key: "1".into(),
                    page_type: WirType::WebPage,
                    title: None,
                    url: None,
                    automation_is_paired: None,
                    automation_name: None,
                    automation_version: None,
                    automation_session_id: None,
                    automation_connection_id: None,
                },
            },
            ApplicationPage {
                application: application("PID:43"),
                page: Page {
                    id: 1,
                    listing_key: "1".into(),
                    page_type: WirType::WebPage,
                    title: None,
                    url: None,
                    automation_is_paired: None,
                    automation_name: None,
                    automation_version: None,
                    automation_session_id: None,
                    automation_connection_id: None,
                },
            },
        ];

        let first = cdp_target_descriptors(&pages, "127.0.0.1", 9222);
        assert_eq!(
            first
                .iter()
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>(),
            ["PID:42:1", "PID:43:1"]
        );
        let (application_id, page) = find_page_in_snapshot(&pages, "PID:43:1")
            .expect("qualified target should resolve to its owning application");
        assert_eq!(application_id, "PID:43");
        assert_eq!(page.id, 1);
    }
    #[tokio::test]
    async fn dropping_a_browser_page_ownership_guard_aborts_its_child_task() {
        let lock = Arc::new(Mutex::new(()));
        let guard = lock.clone().lock_owned().await;
        let (sender, _receiver) = mpsc::channel(1);
        let (cancel, _cancellation) = watch::channel(false);
        let task = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        drop(BrowserPageSession {
            sender,
            cancel,
            task,
            outcome: browser_tasks::outcome(),
        });
        let _released = tokio::time::timeout(Duration::from_secs(1), lock.lock_owned())
            .await
            .unwrap();
    }

    #[test]
    fn auto_attach_tracker_enforces_retry_cooldown_and_resets_on_forget() {
        let mut tracker = AutoAttachTracker::new();
        let now = tokio::time::Instant::now();
        assert!(!tracker.should_skip("PID:42:1", now));
        tracker.in_flight.insert("PID:42:1".into());
        assert!(tracker.should_skip("PID:42:1", now));
        tracker.record_failure("PID:42:1", now);
        assert!(tracker.should_skip("PID:42:1", now + Duration::from_secs(10)));
        assert!(!tracker.should_skip("PID:42:1", now + ATTACH_RETRY_COOLDOWN));
        tracker.forget_target("PID:42:1");
        assert!(!tracker.should_skip("PID:42:1", now));
    }

    #[test]
    fn partial_discovery_fallback_accepts_arrived_pages_and_populates_jscontext_url() {
        let page = ApplicationPage {
            application: Application {
                id: "PID:43".into(),
                bundle_identifier: "com.example.js".into(),
                pid: 43,
                name: "JS".into(),
                availability: AutomationAvailability::Available,
                is_active: true,
                is_proxy: false,
                is_ready: true,
                host_application_identifier: None,
            },
            page: Page {
                id: 9,
                listing_key: "js-9".into(),
                page_type: WirType::JavaScript,
                title: None,
                url: Some(String::new()),
                automation_is_paired: None,
                automation_name: None,
                automation_version: None,
                automation_session_id: None,
                automation_connection_id: None,
            },
        };
        let accepted = accept_discovery_pages(BrowserDiscovery {
            pages: vec![page],
            knowledge: BrowserDiscoveryKnowledge::default(),
            complete: false,
        });
        assert_eq!(accepted.len(), 1);
        let descriptors = cdp_target_descriptors(&accepted, "127.0.0.1", 9222);
        assert_eq!(descriptors[0].url, "jscontext://com.example.js/43/9");
    }

    #[tokio::test]
    async fn cdp_landing_page_escapes_html_and_requires_auth_like_json_list() {
        let xss = "<script>alert('x')</script>";
        let html = render_cdp_index_html(
            "127.0.0.1",
            9222,
            "synthetic-udid-secret",
            Some(&[CdpTargetDescriptor {
                description: String::new(),
                id: "PID:1:1".into(),
                title: xss.into(),
                target_type: "page".into(),
                url: "https://example.test/?q=<tag>".into(),
                web_socket_debugger_url: "ws://127.0.0.1:9222/devtools/page/PID:1:1".into(),
                devtools_frontend_url: None,
            }]),
        );
        assert!(!html.contains(xss));
        assert!(html.contains("&lt;script&gt;alert(&#x27;x&#x27;)&lt;/script&gt;"));
        assert!(!html.contains("synthetic-udid-secret"));
        assert!(html.contains("fetch('/json/list'"));
        assert!(html.contains("The bridge is not responding."));
        assert!(html.contains("target=\"_blank\""));
        assert!(html.contains("title=\""));

        let fixture = crate::access::test_support::PolicyFixture::new(vec![
            crate::access::test_support::grant(
                crate::access::test_support::TOKEN,
                vec![crate::access::Permission::Debug],
            ),
        ]);
        let mut server = lifecycle_tests::state(
            Arc::new(super::super::connection::DeviceInspectorSource),
            Duration::from_secs(1),
        );
        server.udid = crate::access::test_support::DEVICE.into();
        server.access = crate::access::AccessControl::from_file(fixture.path.clone())
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        server.cdp_port = port;
        let router = crate::access::HttpBoundaryArgs::default()
            .validate()
            .unwrap()
            .for_listener(listener.local_addr().unwrap())
            .protect(cdp_router(server), crate::http_diagnostics::ErrorShape::Cdp);
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let unauth = http
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), axum::http::StatusCode::UNAUTHORIZED);
        let bad_host = http
            .get(format!("http://127.0.0.1:{port}/"))
            .header("host", "evil.example:9222")
            .bearer_auth(crate::access::test_support::TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_host.status(), axum::http::StatusCode::FORBIDDEN);
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn page_takeover_signals_registered_session_and_unregisters_cleanly() {
        let target = "PID:99:page-takeover";
        let (guard, mut rx) = PageTakeoverGuard::register(target).await;
        assert!(!*rx.borrow());
        request_cdp_page_takeover(target).await;
        rx.changed().await.unwrap();
        assert!(*rx.borrow());
        guard.unregister().await;
        // Calling takeover after unregister is a harmless no-op.
        request_cdp_page_takeover(target).await;
    }

    #[test]
    fn route_page_output_multiplexes_multiple_sessions_and_handles_create_target_eval() {
        let mut state = BrowserCdpState::new("ios-cli");
        state.refresh(&[ApplicationPage {
            application: Application {
                id: "PID:42".into(),
                bundle_identifier: "com.apple.mobilesafari".into(),
                pid: 42,
                name: "Safari".into(),
                availability: AutomationAvailability::Available,
                is_active: true,
                is_proxy: false,
                is_ready: true,
                host_application_identifier: None,
            },
            page: Page {
                id: 1,
                listing_key: "1".into(),
                page_type: WirType::WebPage,
                title: Some("Tab".into()),
                url: Some("https://example.test/".into()),
                automation_is_paired: None,
                automation_name: None,
                automation_version: None,
                automation_session_id: None,
                automation_connection_id: None,
            },
        }]);
        let s1 = state.register_attachment("PID:42:1").unwrap();
        let s2 = state.register_attachment("PID:42:1").unwrap();
        let mut mux = TargetPageMux::new("owner-1".into());
        let w1 = mux.alloc_wire_id().unwrap();
        let w2 = mux.alloc_wire_id().unwrap();
        let w_create = mux.alloc_wire_id().unwrap();
        mux.pending.insert(w1, (s1.clone(), json!(7)));
        mux.pending.insert(w2, (s2.clone(), json!(7)));
        mux.internal_create.insert(
            w_create,
            (
                json!({"id": 99, "method": "Target.createTarget"}),
                HashSet::new(),
            ),
        );
        let owner_to_target = HashMap::from_iter([("owner-1".into(), "PID:42:1".into())]);
        let mut target_mux = HashMap::from_iter([("PID:42:1".into(), mux)]);

        let (m1, _) = route_page_output_message(
            "owner-1",
            json!({"id": w1, "result": {"ok": 1}}),
            &owner_to_target,
            &mut target_mux,
            &state,
        );
        assert_eq!(
            m1,
            vec![json!({"id": 7, "sessionId": s1, "result": {"ok": 1}})]
        );

        let (m2, _) = route_page_output_message(
            "owner-1",
            json!({"id": w2, "result": {"ok": 2}}),
            &owner_to_target,
            &mut target_mux,
            &state,
        );
        assert_eq!(
            m2,
            vec![json!({"id": 7, "sessionId": s2, "result": {"ok": 2}})]
        );

        let (events, _) = route_page_output_message(
            "owner-1",
            json!({"method": "Console.messageAdded", "params": {}}),
            &owner_to_target,
            &mut target_mux,
            &state,
        );
        assert_eq!(events.len(), 2);

        let (errs, op) = route_page_output_message(
            "owner-1",
            json!({"id": w_create, "result": {"result": {"type": "boolean", "value": false}}}),
            &owner_to_target,
            &mut target_mux,
            &state,
        );
        assert!(op.is_none());
        assert_eq!(errs[0]["id"], 99);
        assert!(errs[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("blocked the popup"));
    }
}
