//! Remote automation lifecycle, commands, result and element semantics.
//! Operates on a supplied client; selectors and JavaScript retain existing bytes.

use super::client::{await_operation, WebInspectorOperation};
use super::retained::admit_id;
use super::{
    AutomationAvailability, Page, WebInspectorClient, WebInspectorError, WebInspectorEvent,
};
use serde::Serialize;
use serde_json::{json, Value as JsonValue};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Id,
    XPath,
    LinkText,
    PartialLinkText,
    Name,
    TagName,
    ClassName,
    CssSelector,
}

impl By {
    fn as_wire(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::XPath => "xpath",
            Self::LinkText => "link text",
            Self::PartialLinkText => "partial link text",
            Self::Name => "name",
            Self::TagName => "tag name",
            Self::ClassName => "class name",
            Self::CssSelector => "css selector",
        }
    }
}

/// WebKit `BrowsingContextPresentation` for
/// `Automation.createBrowsingContext`. The wire values are case-sensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum BrowsingContextPresentation {
    #[serde(rename = "Window")]
    Window,
    #[serde(rename = "Tab")]
    Tab,
}

const FIND_NODES_JS: &str = r#"function(strategy,ancestorElement,query,firstResultOnly,timeoutDuration,callback){ancestorElement=ancestorElement||document;switch(strategy){case"id":strategy="css selector";query="[id=\""+escape(query)+"\"]";break;case"name":strategy="css selector";query="[name=\""+escape(query)+"\"]";break;}switch(strategy){case"css selector":case"link text":case"partial link text":case"tag name":case"class name":case"xpath":break;default: throw{name:"InvalidParameter",message:("Unsupported locator strategy: "+strategy+".")};}function escape(string){return string.replace(/\\/g,"\\\\").replace(/"/g,"\\\"");}function tryToFindNode(){try{switch(strategy){case"css selector":if(firstResultOnly)return ancestorElement.querySelector(query)||null;return Array.from(ancestorElement.querySelectorAll(query));case"link text":let linkTextResult=[];for(let link of ancestorElement.getElementsByTagName("a")){if(link.text.trim()==query){linkTextResult.push(link);if(firstResultOnly)break;}}if(firstResultOnly)return linkTextResult[0]||null;return linkTextResult;case"partial link text":let partialLinkResult=[];for(let link of ancestorElement.getElementsByTagName("a")){if(link.text.includes(query)){partialLinkResult.push(link);if(firstResultOnly)break;}}if(firstResultOnly)return partialLinkResult[0]||null;return partialLinkResult;case"tag name":let tagNameResult=ancestorElement.getElementsByTagName(query);if(firstResultOnly)return tagNameResult[0]||null;return Array.from(tagNameResult);case"class name":let classNameResult=ancestorElement.getElementsByClassName(query);if(firstResultOnly)return classNameResult[0]||null;return Array.from(classNameResult);case"xpath":if(firstResultOnly){let xpathResult=document.evaluate(query,ancestorElement,null,XPathResult.FIRST_ORDERED_NODE_TYPE,null);if(!xpathResult)return null;return xpathResult.singleNodeValue;}let xpathResult=document.evaluate(query,ancestorElement,null,XPathResult.ORDERED_NODE_SNAPSHOT_TYPE,null);if(!xpathResult||!xpathResult.snapshotLength)return[];let arrayResult=[];for(let i=0;i<xpathResult.snapshotLength;++i)arrayResult.push(xpathResult.snapshotItem(i));return arrayResult;}}catch(error){ throw{name:"InvalidSelector",message:error.message};}}const pollInterval=50;let pollUntil=performance.now()+timeoutDuration;function pollForNode(){let result=tryToFindNode();if(typeof result==="string"||result instanceof Node||(result instanceof Array&&result.length)){callback(result);return;}let durationRemaining=pollUntil-performance.now();if(durationRemaining<pollInterval){callback(firstResultOnly?null:[]);return;}setTimeout(pollForNode,pollInterval);}pollForNode();}"#;
const CLICK_ELEMENT_JS: &str = r#"function(element) { element.click(); return null; }"#;
const ELEMENT_TEXT_JS: &str =
    r#"function(element) { return element.innerText.replace(/^[^\S\xa0]+|[^\S\xa0]+$/g, ""); }"#;
const ELEMENT_TAG_JS: &str = r#"function(element) { return element.tagName.toLowerCase(); }"#;
/// Extra local margin above wire `pageLoadTimeout` / `callbackTimeout` so
/// Safari's timeout error envelope arrives before the host deadline invalidates
/// the client connection.
const AUTOMATION_IPC_HEADROOM: Duration = Duration::from_secs(2);
/// Matches Tokio's `far_future` bound (30 years) so `Duration::MAX` and
/// WebKit's `(1 << 53) - 1` ms infinite sentinel never overflow
/// `Instant::checked_add` on macOS/FreeBSD.
const AUTOMATION_MAX_LOCAL_DEADLINE: Duration = Duration::from_secs(86_400 * 365 * 30);

/// Remote automation session state.
///
/// The session tracks only `top_level_handle`; subsequent script and element
/// commands send `browsingContextHandle` and do not carry a `frameHandle`.
/// `Automation.createBrowsingContext` makes the new context active server-side
/// for user interaction, but does not adopt it locally. [`with_page`](Self::with_page)
/// initializes `top_level_handle` to `Some("")`.
#[derive(Debug, Clone)]
pub struct AutomationSession {
    application_id: String,
    bundle_identifier: String,
    session_id: String,
    page_id: Option<u64>,
    top_level_handle: Option<String>,
    implicit_wait_timeout_ms: u64,
    page_load_timeout_ms: u64,
    next_command_id: Option<u64>,
    wait_for_navigation_before_commands: bool,
    close_all_contexts_on_stop: bool,
}

impl AutomationSession {
    pub fn new(application_id: impl Into<String>, bundle_identifier: impl Into<String>) -> Self {
        Self::with_session_id(
            application_id,
            bundle_identifier,
            Uuid::new_v4().to_string().to_uppercase(),
        )
    }

    pub fn with_session_id(
        application_id: impl Into<String>,
        bundle_identifier: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            application_id: application_id.into(),
            bundle_identifier: bundle_identifier.into(),
            session_id: session_id.into(),
            page_id: None,
            top_level_handle: None,
            implicit_wait_timeout_ms: 0,
            page_load_timeout_ms: 3_000_000,
            next_command_id: Some(1),
            wait_for_navigation_before_commands: false,
            close_all_contexts_on_stop: false,
        }
    }

    pub fn with_page(
        application_id: impl Into<String>,
        bundle_identifier: impl Into<String>,
        session_id: impl Into<String>,
        page_id: u64,
    ) -> Self {
        let mut session = Self::with_session_id(application_id, bundle_identifier, session_id);
        session.page_id = Some(page_id);
        session.top_level_handle = Some(String::new());
        session
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn bundle_identifier(&self) -> &str {
        &self.bundle_identifier
    }

    pub fn page_id(&self) -> u64 {
        self.page_id.unwrap_or_default()
    }

    /// Configure the implicit element-wait timeout (ms). For
    /// [`evaluate_js_function`](Self::evaluate_js_function) calls with
    /// `implicit_callback = true` and a non-zero timeout, sends
    /// `callbackTimeout = timeout_ms.saturating_add(1_000)` and waits locally
    /// for that duration plus 2 seconds of IPC headroom (capped at 30 years
    /// and [`WebInspectorClient::set_operation_timeout`]).
    pub fn set_implicit_wait_timeout(&mut self, timeout: Duration) {
        self.implicit_wait_timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    }

    /// The handle adopted by [`start_session`](Self::start_session) /
    /// [`switch_to_window`](Self::switch_to_window): what `navigate` acts on.
    /// [`with_page`](Self::with_page) initializes this to `Some("")`.
    pub fn top_level_handle(&self) -> Option<&str> {
        self.top_level_handle.as_deref()
    }

    /// Configure the navigation `pageLoadTimeout` wire field (ms) and the local
    /// client deadline for [`wait_for_navigation_to_complete`](Self::wait_for_navigation_to_complete),
    /// [`navigate`](Self::navigate), [`go_back`](Self::go_back),
    /// [`go_forward`](Self::go_forward), and [`refresh`](Self::refresh). Non-zero
    /// values add 2 seconds of local IPC headroom above `pageLoadTimeout` so
    /// Safari's wire timeout error can arrive before client invalidation, and
    /// the local deadline is capped at 30 years (preventing clock overflow on
    /// `Duration::MAX` or WebKit's `(1 << 53) - 1` ms sentinel) and by
    /// [`WebInspectorClient::set_operation_timeout`]. Defaults to 3_000_000 ms,
    /// matching pymobiledevice3's `AutomationSession`. A zero value sends
    /// `pageLoadTimeout: 0` while preserving the legacy 10-second local wait.
    pub fn set_page_load_timeout(&mut self, timeout: Duration) {
        self.page_load_timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    }

    fn page_load_deadline(&self) -> Duration {
        wire_timeout_deadline(self.page_load_timeout_ms)
    }

    fn implicit_wait_deadline(&self, implicit_callback: bool) -> Duration {
        if implicit_callback && self.implicit_wait_timeout_ms > 0 {
            wire_timeout_deadline(self.implicit_wait_timeout_ms.saturating_add(1_000))
        } else {
            Duration::from_secs(10)
        }
    }

    /// When enabled, send `Automation.waitForNavigationToComplete` before
    /// `find_elements`, `current_url`, `get_title`, `navigate`, `go_back`,
    /// `go_forward`, and `refresh`. Defaults to `false` to preserve the wire
    /// sequence expected by single-step callers and strict mock peers.
    pub fn set_wait_for_navigation_before_commands(&mut self, enabled: bool) {
        self.wait_for_navigation_before_commands = enabled;
    }

    /// When enabled, `stop_session` queries `Automation.getBrowsingContexts`
    /// and attempts to close every returned handle (falling back to
    /// `top_level_handle`). Defaults to `false` to preserve single-context
    /// teardown sequences expected by strict mock peers.
    pub fn set_close_all_contexts_on_stop(&mut self, enabled: bool) {
        self.close_all_contexts_on_stop = enabled;
    }

    pub async fn wait_for_navigation_to_complete<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<(), WebInspectorError> {
        let handle = self.require_top_level_handle()?;
        let _ = self
            .send_command_and_wait(
                client,
                "waitForNavigationToComplete",
                json!({
                    "browsingContextHandle": handle,
                    "pageLoadTimeout": self.page_load_timeout_ms,
                }),
                self.page_load_deadline(),
            )
            .await?;
        Ok(())
    }

    async fn maybe_wait_for_navigation<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<(), WebInspectorError> {
        if self.wait_for_navigation_before_commands {
            self.wait_for_navigation_to_complete(client).await?;
        }
        Ok(())
    }

    /// One capped total covers the automation request, listings and socket
    /// setup. An abandoned committed request invalidates the client; page_id
    /// is updated only after both discovery stages complete.
    pub async fn attach<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        timeout_duration: Duration,
    ) -> Result<(), WebInspectorError> {
        let deadline = client.deadline(Some(timeout_duration))?;
        if matches!(
            client.automation_availability(),
            Some(AutomationAvailability::NotAvailable)
        ) {
            return Err(WebInspectorError::Protocol(
                "remote automation is not available".to_string(),
            ));
        }
        let mut operation = WebInspectorOperation::with_deadline(client, deadline)?;
        let result = await_operation(deadline, "attach WebInspector automation session", async {
            operation
                .client
                .request_automation_session(&self.session_id, &self.application_id)
                .await?;
            operation.commit();
            operation
                .client
                .request_listing(&self.application_id)
                .await?;
            let page = self
                .wait_for_automation_page(operation.client, false)
                .await?;
            operation
                .client
                .send_socket_setup(&self.session_id, &self.application_id, page.id, true)
                .await?;
            operation
                .client
                .request_listing(&self.application_id)
                .await?;
            self.wait_for_automation_page(operation.client, true).await
        })
        .await;
        let page = operation.finish(result)?;
        self.page_id = Some(page.id);
        Ok(())
    }

    pub async fn start_session<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<String, WebInspectorError> {
        let response = self
            .send_command_and_wait(
                client,
                "createBrowsingContext",
                JsonValue::Object(Default::default()),
                Duration::from_secs(10),
            )
            .await?;
        let handle = response
            .get("handle")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                WebInspectorError::Protocol(
                    "Automation.createBrowsingContext missing result.handle".to_string(),
                )
            })?
            .to_string();
        self.top_level_handle = Some(handle.clone());
        Ok(handle)
    }

    pub async fn stop_session<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<(), WebInspectorError> {
        if self.top_level_handle.is_none() && !self.close_all_contexts_on_stop {
            return Ok(());
        }
        let fallback = self.top_level_handle.clone();
        let handles = if self.close_all_contexts_on_stop {
            match self
                .send_command_and_wait(
                    client,
                    "getBrowsingContexts",
                    JsonValue::Object(Default::default()),
                    Duration::from_secs(10),
                )
                .await
            {
                Ok(response) => {
                    let listed = extract_browsing_context_handles(&response);
                    if listed.is_empty() {
                        fallback.into_iter().collect::<Vec<_>>()
                    } else {
                        listed
                    }
                }
                Err(error) => {
                    if !client.is_usable() {
                        return Err(error);
                    }
                    fallback.into_iter().collect::<Vec<_>>()
                }
            }
        } else {
            fallback.into_iter().collect::<Vec<_>>()
        };
        if handles.is_empty() {
            self.top_level_handle = None;
            return Ok(());
        }
        let mut first_error = None;
        for handle in handles {
            if !client.is_usable() {
                break;
            }
            if let Err(error) = self
                .send_command_and_wait(
                    client,
                    "closeBrowsingContext",
                    json!({ "handle": handle }),
                    Duration::from_secs(10),
                )
                .await
            {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        self.top_level_handle = None;
        Ok(())
    }

    /// Adopt `handle` as this session's top-level browsing context without any
    /// wire traffic -- pymobiledevice3's
    /// `switch_to_top_level_browsing_context()`.
    pub fn switch_to_top_level_browsing_context(&mut self, handle: impl Into<String>) {
        self.top_level_handle = Some(handle.into());
    }

    /// `Automation.getBrowsingContexts` -> every context handle in the session
    /// (pymobiledevice3's `get_window_handles()`). `navigate` keeps acting on
    /// the top-level handle; this list is what a caller enumerates. Returns
    /// `WebInspectorError::Protocol` if the result lacks a `contexts` array.
    pub async fn window_handles<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<Vec<String>, WebInspectorError> {
        let response = self
            .send_command_and_wait(
                client,
                "getBrowsingContexts",
                JsonValue::Object(Default::default()),
                Duration::from_secs(10),
            )
            .await?;
        parse_browsing_context_handles(&response)
    }

    /// `Automation.createBrowsingContext{presentationHint}` -> the new handle.
    /// `Some(BrowsingContextPresentation::Tab)` matches pymobiledevice3's
    /// `create_window("tab")` (which capitalizes to WebKit's case-sensitive
    /// `"Tab"` wire value); `None` omits `presentationHint`. The new context is
    /// active server-side for user interaction, but this does not adopt the
    /// handle locally (the caller switches, as in the WebDriver flow).
    pub async fn create_window<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        presentation_hint: Option<BrowsingContextPresentation>,
    ) -> Result<String, WebInspectorError> {
        let params = match presentation_hint {
            Some(hint) => json!({ "presentationHint": hint }),
            None => JsonValue::Object(Default::default()),
        };
        let response = self
            .send_command_and_wait(
                client,
                "createBrowsingContext",
                params,
                Duration::from_secs(10),
            )
            .await?;
        response
            .get("handle")
            .and_then(JsonValue::as_str)
            .filter(|handle| !handle.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                WebInspectorError::Protocol(
                    "Automation.createBrowsingContext missing result.handle".to_string(),
                )
            })
    }

    /// `Automation.switchToBrowsingContext{browsingContextHandle, frameHandle}`
    /// -- pymobiledevice3's `switch_to_browsing_context_frame()`.
    pub async fn switch_to_browsing_context_frame<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        context: &str,
        frame: &str,
    ) -> Result<(), WebInspectorError> {
        let _ = self
            .send_command_and_wait(
                client,
                "switchToBrowsingContext",
                json!({ "browsingContextHandle": context, "frameHandle": frame }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    /// pymobiledevice3's `switch_to_window(handle)`: switch the frame, then
    /// adopt the handle so `navigate` targets it. This is the one step between
    /// [`create_window`](Self::create_window)`(Some(BrowsingContextPresentation::Tab))`
    /// and navigating the NEW tab only.
    pub async fn switch_to_window<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        handle: &str,
    ) -> Result<(), WebInspectorError> {
        self.switch_to_browsing_context_frame(client, handle, "")
            .await?;
        self.top_level_handle = Some(handle.to_string());
        Ok(())
    }

    pub async fn navigate<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        url: &str,
    ) -> Result<(), WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        let handle = self.require_top_level_handle()?;
        let _ = self
            .send_command_and_wait(
                client,
                "navigateBrowsingContext",
                json!({
                    "handle": handle,
                    "pageLoadTimeout": self.page_load_timeout_ms,
                    "url": url,
                }),
                self.page_load_deadline(),
            )
            .await?;
        Ok(())
    }

    pub async fn go_back<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<(), WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        let handle = self.require_top_level_handle()?;
        let _ = self
            .send_command_and_wait(
                client,
                "goBackInBrowsingContext",
                json!({
                    "handle": handle,
                    "pageLoadTimeout": self.page_load_timeout_ms,
                }),
                self.page_load_deadline(),
            )
            .await?;
        Ok(())
    }

    pub async fn go_forward<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<(), WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        let handle = self.require_top_level_handle()?;
        let _ = self
            .send_command_and_wait(
                client,
                "goForwardInBrowsingContext",
                json!({
                    "handle": handle,
                    "pageLoadTimeout": self.page_load_timeout_ms,
                }),
                self.page_load_deadline(),
            )
            .await?;
        Ok(())
    }

    pub async fn refresh<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<(), WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        let handle = self.require_top_level_handle()?;
        let _ = self
            .send_command_and_wait(
                client,
                "reloadBrowsingContext",
                json!({
                    "handle": handle,
                    "pageLoadTimeout": self.page_load_timeout_ms,
                }),
                self.page_load_deadline(),
            )
            .await?;
        Ok(())
    }

    pub async fn current_url<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<Option<String>, WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        let context = self.get_browsing_context(client).await?;
        Ok(context
            .get("url")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned))
    }

    pub async fn execute_script<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        script: &str,
        args: &[JsonValue],
    ) -> Result<JsonValue, WebInspectorError> {
        let handle = self.require_top_level_handle()?;
        let response = self
            .send_command_and_wait(
                client,
                "evaluateJavaScriptFunction",
                json!({
                    "browsingContextHandle": handle,
                    "function": format!("function(){{\n{script}\n}}"),
                    "arguments": args.iter().map(stringify_automation_argument).collect::<Result<Vec<_>, _>>()?,
                }),
                Duration::from_secs(10),
            )
            .await?;
        decode_automation_result(&response)
    }

    pub async fn evaluate_js_function<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        function: &str,
        args: &[JsonValue],
        implicit_callback: bool,
    ) -> Result<JsonValue, WebInspectorError> {
        let handle = self.require_top_level_handle()?;
        let mut params = serde_json::Map::from_iter([
            (
                "browsingContextHandle".to_string(),
                JsonValue::String(handle),
            ),
            (
                "function".to_string(),
                JsonValue::String(function.to_string()),
            ),
            (
                "arguments".to_string(),
                JsonValue::Array(
                    args.iter()
                        .map(stringify_automation_argument)
                        .collect::<Result<Vec<_>, _>>()?,
                ),
            ),
        ]);
        if implicit_callback {
            params.insert(
                "expectsImplicitCallbackArgument".to_string(),
                JsonValue::Bool(true),
            );
            if self.implicit_wait_timeout_ms > 0 {
                params.insert(
                    "callbackTimeout".to_string(),
                    JsonValue::from(self.implicit_wait_timeout_ms.saturating_add(1_000)),
                );
            }
        }
        let deadline = self.implicit_wait_deadline(implicit_callback);
        let response = self
            .send_command_and_wait(
                client,
                "evaluateJavaScriptFunction",
                JsonValue::Object(params),
                deadline,
            )
            .await?;
        decode_automation_result(&response)
    }

    pub async fn get_title<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<String, WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        Ok(self
            .evaluate_js_function(client, "function() { return document.title; }", &[], false)
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    pub async fn get_page_source<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<String, WebInspectorError> {
        Ok(self
            .evaluate_js_function(
                client,
                "function() { return document.documentElement.outerHTML; }",
                &[],
                false,
            )
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    pub async fn screenshot_base64<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<String, WebInspectorError> {
        let handle = self.require_top_level_handle()?;
        let response = self
            .send_command_and_wait(
                client,
                "takeScreenshot",
                json!({
                    "handle": handle,
                    "clipToViewport": true,
                }),
                Duration::from_secs(10),
            )
            .await?;
        response
            .get("data")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                WebInspectorError::Protocol(
                    "Automation.takeScreenshot missing result.data".to_string(),
                )
            })
    }

    pub async fn find_element<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        by: By,
        value: &str,
    ) -> Result<Option<JsonValue>, WebInspectorError> {
        Ok(self
            .find_elements_internal(client, by, value, true, None)
            .await?
            .into_iter()
            .next())
    }

    pub async fn find_elements<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        by: By,
        value: &str,
        single: bool,
    ) -> Result<Vec<JsonValue>, WebInspectorError> {
        self.find_elements_internal(client, by, value, single, None)
            .await
    }

    pub async fn click_element<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        element: &JsonValue,
    ) -> Result<(), WebInspectorError> {
        let _ = self
            .evaluate_js_function(
                client,
                CLICK_ELEMENT_JS,
                std::slice::from_ref(element),
                false,
            )
            .await?;
        Ok(())
    }

    pub async fn element_text<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        element: &JsonValue,
    ) -> Result<String, WebInspectorError> {
        Ok(self
            .evaluate_js_function(
                client,
                ELEMENT_TEXT_JS,
                std::slice::from_ref(element),
                false,
            )
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    pub async fn element_tag_name<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        element: &JsonValue,
    ) -> Result<String, WebInspectorError> {
        Ok(self
            .evaluate_js_function(client, ELEMENT_TAG_JS, std::slice::from_ref(element), false)
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    async fn get_browsing_context<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
    ) -> Result<JsonValue, WebInspectorError> {
        let handle = self.require_top_level_handle()?;
        let response = self
            .send_command_and_wait(
                client,
                "getBrowsingContext",
                json!({ "handle": handle }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(response
            .get("context")
            .cloned()
            .unwrap_or(JsonValue::Object(Default::default())))
    }

    async fn find_elements_internal<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        by: By,
        value: &str,
        single: bool,
        root: Option<JsonValue>,
    ) -> Result<Vec<JsonValue>, WebInspectorError> {
        self.maybe_wait_for_navigation(client).await?;
        let (strategy, query) = normalized_locator(by, value);
        let response = self
            .evaluate_js_function(
                client,
                FIND_NODES_JS,
                &[
                    JsonValue::String(strategy),
                    root.unwrap_or(JsonValue::Null),
                    JsonValue::String(query),
                    JsonValue::Bool(single),
                    JsonValue::from(self.implicit_wait_timeout_ms),
                ],
                true,
            )
            .await?;

        Ok(match response {
            JsonValue::Null => Vec::new(),
            JsonValue::Array(values) => values,
            other => vec![other],
        })
    }

    /// Send and correlate an Automation command under one total deadline capped
    /// by [`WebInspectorClient::set_operation_timeout`]. `method` must be
    /// unprefixed because `send_command` unconditionally prepends
    /// `"Automation."`.
    ///
    /// Response and error semantics diverge from
    /// [`crate::webinspector::InspectorSession::send_command_and_wait`]: the
    /// response waiter unwraps
    /// `result` (defaulting to `{}` when absent) and maps wire `error`
    /// envelopes to
    /// `Err(WebInspectorError::Protocol("automation command failed: {error}"))`,
    /// while keeping the client usable via `finish_response`. Cancellation or
    /// failure after sending invalidates the client, preventing late replies
    /// from being reused by another session. Unrelated events are restored in
    /// order within local count/compact-JSON byte limits.
    pub async fn send_command_and_wait<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        method: &str,
        params: JsonValue,
        timeout_duration: Duration,
    ) -> Result<JsonValue, WebInspectorError> {
        let deadline = client.deadline(Some(timeout_duration))?;
        let mut operation = WebInspectorOperation::with_deadline(client, deadline)?;
        let mut matched = false;
        let result = await_operation(deadline, "execute WebInspector automation command", async {
            let command_id = self.send_command(operation.client, method, params).await?;
            operation.commit();
            self.wait_for_response(&mut operation, command_id, &mut matched)
                .await
        })
        .await;
        if matched {
            operation.finish_response(result)
        } else {
            operation.finish(result)
        }
    }

    async fn send_command<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        client: &mut WebInspectorClient<S>,
        method: &str,
        params: JsonValue,
    ) -> Result<u64, WebInspectorError> {
        client.deadline(None)?;
        let page_id = self.page_id.ok_or_else(|| {
            WebInspectorError::Protocol("automation session has not attached to a page".to_string())
        })?;
        let command_id = admit_id(self.next_command_id)?;
        self.next_command_id = command_id.checked_add(1);
        client
            .send_socket_data(
                &self.session_id,
                &self.application_id,
                page_id,
                &json!({
                    "id": command_id,
                    "method": format!("Automation.{method}"),
                    "params": params,
                }),
            )
            .await?;
        Ok(command_id)
    }

    async fn wait_for_response<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        operation: &mut WebInspectorOperation<'_, S>,
        command_id: u64,
        matched: &mut bool,
    ) -> Result<JsonValue, WebInspectorError> {
        loop {
            let event = operation.client.next_socket_data().await?;
            if let WebInspectorEvent::SocketData { message, .. } = &event {
                if message.get("id").and_then(JsonValue::as_u64) == Some(command_id) {
                    *matched = true;
                    if let Some(error) = message.get("error") {
                        return Err(WebInspectorError::Protocol(format!(
                            "automation command failed: {error}"
                        )));
                    }
                    return Ok(message
                        .get("result")
                        .cloned()
                        .unwrap_or(JsonValue::Object(Default::default())));
                }
            }
            operation.preserve(event)?;
            tokio::task::yield_now().await;
        }
    }

    async fn wait_for_automation_page<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        client: &mut WebInspectorClient<S>,
        require_connection_id: bool,
    ) -> Result<Page, WebInspectorError> {
        loop {
            if let Some(page) =
                client.automation_page_by_session(&self.application_id, &self.session_id)
            {
                if !require_connection_id || page.automation_connection_id.is_some() {
                    return Ok(page.clone());
                }
            }
            let _ = client.next_event().await?;
            tokio::task::yield_now().await;
        }
    }

    fn require_top_level_handle(&self) -> Result<String, WebInspectorError> {
        self.top_level_handle.clone().ok_or_else(|| {
            WebInspectorError::Protocol(
                "automation session has not started a browsing context".to_string(),
            )
        })
    }
}

fn stringify_automation_argument(value: &JsonValue) -> Result<JsonValue, WebInspectorError> {
    Ok(JsonValue::String(serde_json::to_string(value)?))
}

fn decode_automation_result(value: &JsonValue) -> Result<JsonValue, WebInspectorError> {
    match value.get("result") {
        Some(JsonValue::String(result)) => Ok(serde_json::from_str(result)?),
        Some(other) => Ok(other.clone()),
        None => Ok(JsonValue::Null),
    }
}

fn extract_browsing_context_handles(response: &JsonValue) -> Vec<String> {
    response
        .get("contexts")
        .and_then(JsonValue::as_array)
        .map(|contexts| collect_browsing_context_handles(contexts))
        .unwrap_or_default()
}

fn parse_browsing_context_handles(response: &JsonValue) -> Result<Vec<String>, WebInspectorError> {
    let contexts = response
        .get("contexts")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| {
            WebInspectorError::Protocol(
                "Automation.getBrowsingContexts missing result.contexts array".to_string(),
            )
        })?;
    Ok(collect_browsing_context_handles(contexts))
}

fn collect_browsing_context_handles(contexts: &[JsonValue]) -> Vec<String> {
    contexts
        .iter()
        .filter_map(|context| context.get("handle").and_then(JsonValue::as_str))
        .filter(|handle| !handle.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn wire_timeout_deadline(timeout_ms: u64) -> Duration {
    if timeout_ms == 0 {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(timeout_ms)
            .saturating_add(AUTOMATION_IPC_HEADROOM)
            .min(AUTOMATION_MAX_LOCAL_DEADLINE)
    }
}

fn normalized_locator(by: By, value: &str) -> (String, String) {
    match by {
        By::Id => ("css selector".to_string(), format!("[id=\"{value}\"]")),
        By::Name => ("css selector".to_string(), format!("[name=\"{value}\"]")),
        By::ClassName => ("css selector".to_string(), format!(".{value}")),
        By::TagName => ("css selector".to_string(), value.to_string()),
        _ => (by.as_wire().to_string(), value.to_string()),
    }
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn native_discovery_automation_write_deadlines_keep_elapsed() {
        for command in [false, true] {
            let (stream, _peer) = duplex(1);
            let mut client = WebInspectorClient::with_connection_id(stream, "owned-private");
            let mut session = AutomationSession::with_page(
                "PID:42",
                "com.apple.mobilesafari",
                "owned-private",
                1,
            );
            let duration = Duration::from_millis(5);
            let error = if command {
                session
                    .send_command_and_wait(&mut client, "Runtime.evaluate", json!({}), duration)
                    .await
                    .unwrap_err()
            } else {
                session.attach(&mut client, duration).await.unwrap_err()
            };
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Timeout);
            assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
        }
    }

    #[test]
    fn normalized_locator_rewrites_common_dom_strategies() {
        assert_eq!(
            normalized_locator(By::ClassName, "hero"),
            ("css selector".into(), ".hero".into())
        );
        assert_eq!(
            normalized_locator(By::Id, "main"),
            ("css selector".into(), "[id=\"main\"]".into())
        );
        assert_eq!(
            normalized_locator(By::TagName, "button"),
            ("css selector".into(), "button".into())
        );
    }

    #[tokio::test]
    async fn automation_attach_timeout_covers_initial_writes() {
        // A one-byte duplex with no reader forces the first plist write to
        // remain pending. The public attach timeout must cover that write,
        // rather than only the later application-list wait.
        let (client_stream, _server_stream) = duplex(1);
        let mut client = WebInspectorClient::with_connection_id(client_stream, "TEST");
        let mut session =
            AutomationSession::with_session_id("PID:42", "com.apple.mobilesafari", "TEST-SESSION");

        let error = session
            .attach(&mut client, Duration::from_millis(10))
            .await
            .expect_err("a stalled setup write must time out");
        assert_eq!(error.timeout_duration(), Some(Duration::from_millis(10)));
        assert!(crate::test_native::has_source::<tokio::time::error::Elapsed>(&error));
    }

    #[tokio::test]
    async fn wait_for_navigation_runs_before_commands_when_enabled() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (stream, mut peer) = duplex(16 * 1024);
        let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
        let mut session = AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
        session.set_wait_for_navigation_before_commands(true);
        session.top_level_handle = Some("ctx-1".into());

        let caller = session.get_title(&mut client);
        let server = async {
            let first = payload(&request(&mut peer).await);
            assert_eq!(first["method"], "Automation.waitForNavigationToComplete");
            assert_eq!(first["params"]["browsingContextHandle"], "ctx-1");
            peer.write_all(&socket(json!({"id": first["id"], "result": {}})))
                .await
                .unwrap();

            let second = payload(&request(&mut peer).await);
            assert_eq!(second["method"], "Automation.evaluateJavaScriptFunction");
            peer.write_all(&socket(
                json!({"id": second["id"], "result": {"result": "\"Ready\""}}),
            ))
            .await
            .unwrap();
        };
        let (title, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        assert_eq!(title.unwrap(), "Ready");
        drop(client);
        let mut trailing = Vec::new();
        peer.read_to_end(&mut trailing).await.unwrap();
        assert!(trailing.is_empty());
    }

    #[tokio::test]
    async fn stop_session_closes_all_contexts_and_falls_back_to_top_level_handle() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::AsyncWriteExt;
        let (stream, mut peer) = duplex(16 * 1024);
        let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
        let mut session = AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
        session.set_close_all_contexts_on_stop(true);
        session.top_level_handle = Some("ctx-1".into());

        let caller = session.stop_session(&mut client);
        let server = async {
            let list = payload(&request(&mut peer).await);
            assert_eq!(list["method"], "Automation.getBrowsingContexts");
            peer.write_all(&socket(json!({
                "id": list["id"],
                "result": {"contexts": [{"handle": "ctx-1"}, {"handle": "ctx-2"}]}
            })))
            .await
            .unwrap();

            let mut closed = Vec::new();
            for _ in 0..2 {
                let close = payload(&request(&mut peer).await);
                assert_eq!(close["method"], "Automation.closeBrowsingContext");
                closed.push(close["params"]["handle"].as_str().unwrap().to_string());
                peer.write_all(&socket(json!({"id": close["id"], "result": {}})))
                    .await
                    .unwrap();
            }
            closed
        };
        let (res, closed) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        res.unwrap();
        assert_eq!(closed, vec!["ctx-1", "ctx-2"]);
        assert!(session.top_level_handle.is_none());

        // Case 2: getBrowsingContexts returns protocol error -> falls back to top_level_handle.
        let (stream, mut peer) = duplex(16 * 1024);
        let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
        let mut session = AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
        session.set_close_all_contexts_on_stop(true);
        session.top_level_handle = Some("ctx-fallback".into());

        let caller = session.stop_session(&mut client);
        let server = async {
            let list = payload(&request(&mut peer).await);
            assert_eq!(list["method"], "Automation.getBrowsingContexts");
            peer.write_all(&socket(json!({
                "id": list["id"],
                "error": {"code": -32601, "message": "not supported"}
            })))
            .await
            .unwrap();

            let close = payload(&request(&mut peer).await);
            assert_eq!(close["method"], "Automation.closeBrowsingContext");
            assert_eq!(close["params"]["handle"], "ctx-fallback");
            peer.write_all(&socket(json!({"id": close["id"], "result": {}})))
                .await
                .unwrap();
        };
        let (res, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        res.unwrap();
        assert!(session.top_level_handle.is_none());
    }

    #[tokio::test]
    async fn automation_window_methods_issue_context_commands_and_update_handle() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (stream, mut peer) = duplex(16 * 1024);
        let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
        let mut session = AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
        session.set_page_load_timeout(Duration::from_millis(20_000));
        assert_eq!(session.page_load_timeout_ms, 20_000);
        session.switch_to_top_level_browsing_context("ctx-0");
        assert_eq!(session.top_level_handle(), Some("ctx-0"));

        let caller = async {
            let handles = session.window_handles(&mut client).await?;
            assert_eq!(session.top_level_handle(), Some("ctx-0"));
            let new_handle = session
                .create_window(&mut client, Some(BrowsingContextPresentation::Tab))
                .await?;
            assert_eq!(session.top_level_handle(), Some("ctx-0"));
            session.switch_to_window(&mut client, &new_handle).await?;
            assert_eq!(session.top_level_handle(), Some("ctx-new"));
            session
                .switch_to_browsing_context_frame(&mut client, &new_handle, "frame-2")
                .await?;
            let empty_hint = session.create_window(&mut client, None).await?;
            assert_eq!(session.top_level_handle(), Some("ctx-new"));
            session
                .navigate(&mut client, "https://example.test/")
                .await?;
            assert_eq!(session.top_level_handle(), Some("ctx-new"));
            Ok::<_, WebInspectorError>((handles, new_handle, empty_hint))
        };
        let server = async {
            let list = payload(&request(&mut peer).await);
            assert_eq!(list["method"], "Automation.getBrowsingContexts");
            assert_eq!(list["params"], json!({}));
            peer.write_all(&socket(json!({
                "id": list["id"],
                "result": {"contexts": [
                    {"handle": "ctx-1"}, {"handle": ""}, {"handle": "ctx-2"}
                ]}
            })))
            .await
            .unwrap();

            let create = payload(&request(&mut peer).await);
            assert_eq!(create["method"], "Automation.createBrowsingContext");
            assert_eq!(create["params"], json!({"presentationHint": "Tab"}));
            peer.write_all(&socket(
                json!({"id": create["id"], "result": {"handle": "ctx-new"}}),
            ))
            .await
            .unwrap();

            let switch = payload(&request(&mut peer).await);
            assert_eq!(switch["method"], "Automation.switchToBrowsingContext");
            assert_eq!(
                switch["params"],
                json!({"browsingContextHandle": "ctx-new", "frameHandle": ""})
            );
            peer.write_all(&socket(json!({"id": switch["id"], "result": {}})))
                .await
                .unwrap();

            let frame = payload(&request(&mut peer).await);
            assert_eq!(frame["method"], "Automation.switchToBrowsingContext");
            assert_eq!(
                frame["params"],
                json!({"browsingContextHandle": "ctx-new", "frameHandle": "frame-2"})
            );
            peer.write_all(&socket(json!({"id": frame["id"], "result": {}})))
                .await
                .unwrap();

            let empty = payload(&request(&mut peer).await);
            assert_eq!(empty["method"], "Automation.createBrowsingContext");
            assert_eq!(empty["params"], json!({}));
            peer.write_all(&socket(
                json!({"id": empty["id"], "result": {"handle": "ctx-empty"}}),
            ))
            .await
            .unwrap();

            let navigate = payload(&request(&mut peer).await);
            assert_eq!(navigate["method"], "Automation.navigateBrowsingContext");
            assert_eq!(
                navigate["params"],
                json!({
                    "handle": "ctx-new",
                    "pageLoadTimeout": 20_000,
                    "url": "https://example.test/",
                })
            );
            peer.write_all(&socket(json!({"id": navigate["id"], "result": {}})))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        let (handles, new_handle, empty_hint) = result.unwrap();
        assert_eq!(handles, vec!["ctx-1", "ctx-2"]);
        assert_eq!(new_handle, "ctx-new");
        assert_eq!(empty_hint, "ctx-empty");
        assert_eq!(session.top_level_handle(), Some("ctx-new"));
        assert!(client.is_usable());
        drop(client);
        let mut trailing = Vec::new();
        peer.read_to_end(&mut trailing).await.unwrap();
        assert!(trailing.is_empty());
    }

    #[tokio::test]
    async fn automation_create_window_rejects_missing_or_empty_handle() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for result in [json!({}), json!({"handle": ""})] {
            let (stream, mut peer) = duplex(16 * 1024);
            let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
            let mut session =
                AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
            session.switch_to_top_level_browsing_context("ctx-0");

            let caller = session.create_window(&mut client, Some(BrowsingContextPresentation::Tab));
            let server = async {
                let create = payload(&request(&mut peer).await);
                assert_eq!(create["method"], "Automation.createBrowsingContext");
                assert_eq!(create["params"], json!({"presentationHint": "Tab"}));
                peer.write_all(&socket(json!({"id": create["id"], "result": result})))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(caller, server)
            })
            .await
            .unwrap();
            let error = result.expect_err("missing result.handle must fail");
            assert!(matches!(error, WebInspectorError::Protocol(_)));
            assert_eq!(crate::classify_error(&error), crate::ErrorClass::Protocol);
            assert!(error.to_string().contains("missing result.handle"));
            assert_eq!(session.top_level_handle(), Some("ctx-0"));
            assert!(client.is_usable());
            drop(client);
            let mut trailing = Vec::new();
            peer.read_to_end(&mut trailing).await.unwrap();
            assert!(trailing.is_empty());
        }
    }

    #[tokio::test]
    async fn automation_switch_to_window_protocol_error_preserves_handle_and_client() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (stream, mut peer) = duplex(16 * 1024);
        let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
        let mut session = AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
        session.switch_to_top_level_browsing_context("ctx-0");

        let caller = session.switch_to_window(&mut client, "ctx-bad");
        let server = async {
            let switch = payload(&request(&mut peer).await);
            assert_eq!(switch["method"], "Automation.switchToBrowsingContext");
            assert_eq!(
                switch["params"],
                json!({"browsingContextHandle": "ctx-bad", "frameHandle": ""})
            );
            peer.write_all(&socket(json!({
                "id": switch["id"],
                "error": {"code": -32601, "message": "context not found"}
            })))
            .await
            .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(caller, server)
        })
        .await
        .unwrap();
        let error = result.expect_err("protocol error must fail");
        assert!(matches!(error, WebInspectorError::Protocol(_)));
        assert!(error.to_string().contains("automation command failed:"));
        assert_eq!(session.top_level_handle(), Some("ctx-0"));
        assert!(client.is_usable());
        drop(client);
        let mut trailing = Vec::new();
        peer.read_to_end(&mut trailing).await.unwrap();
        assert!(trailing.is_empty());
    }

    #[tokio::test]
    async fn automation_window_handles_rejects_missing_contexts_array() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for result in [json!({}), json!({"contexts": "not-an-array"})] {
            let (stream, mut peer) = duplex(16 * 1024);
            let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
            let mut session =
                AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);

            let caller = session.window_handles(&mut client);
            let server = async {
                let list = payload(&request(&mut peer).await);
                assert_eq!(list["method"], "Automation.getBrowsingContexts");
                peer.write_all(&socket(json!({"id": list["id"], "result": result})))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(caller, server)
            })
            .await
            .unwrap();
            let error = result.expect_err("missing contexts array must fail");
            assert!(matches!(error, WebInspectorError::Protocol(_)));
            assert!(error.to_string().contains("missing result.contexts array"));
            assert!(client.is_usable());
            drop(client);
            let mut trailing = Vec::new();
            peer.read_to_end(&mut trailing).await.unwrap();
            assert!(trailing.is_empty());
        }
    }

    #[tokio::test]
    async fn automation_navigation_client_deadline_tracks_page_load_timeout_and_cap() {
        use super::super::lifecycle_session_tests::{payload, request};

        for (page_load_ms, cap_ms, expected_ms) in
            [(25_u64, Some(40_u64), 40_u64), (100, Some(10), 10)]
        {
            let (stream, mut peer) = duplex(16 * 1024);
            let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
            client.set_operation_timeout(cap_ms.map(Duration::from_millis));
            let mut session =
                AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
            session.set_page_load_timeout(Duration::from_millis(page_load_ms));

            let caller = session.navigate(&mut client, "https://example.test/");
            let server = async {
                let navigate = payload(&request(&mut peer).await);
                assert_eq!(navigate["method"], "Automation.navigateBrowsingContext");
                assert_eq!(navigate["params"]["pageLoadTimeout"], page_load_ms);
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(caller, server)
            })
            .await
            .unwrap();
            let error = result.expect_err("unanswered navigation must time out");
            assert_eq!(
                error.timeout_duration(),
                Some(Duration::from_millis(expected_ms))
            );
            assert!(!client.is_usable());
        }
    }

    #[tokio::test]
    async fn automation_max_timeouts_do_not_overflow_local_deadline() {
        use super::super::lifecycle_session_tests::{payload, request, socket};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        {
            let (stream, mut peer) = duplex(16 * 1024);
            let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
            client.set_operation_timeout(None);
            let mut session =
                AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
            session.set_page_load_timeout(Duration::MAX);

            let caller = session.navigate(&mut client, "https://example.test/");
            let server = async {
                let navigate = payload(&request(&mut peer).await);
                assert_eq!(navigate["method"], "Automation.navigateBrowsingContext");
                assert_eq!(navigate["params"]["pageLoadTimeout"], u64::MAX);
                peer.write_all(&socket(json!({"id": navigate["id"], "result": {}})))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(caller, server)
            })
            .await
            .unwrap();
            assert!(result.is_ok());
            assert!(client.is_usable());
            drop(client);
            let mut trailing = Vec::new();
            peer.read_to_end(&mut trailing).await.unwrap();
            assert!(trailing.is_empty());
        }

        {
            let (stream, mut peer) = duplex(16 * 1024);
            let mut client = WebInspectorClient::with_connection_id(stream, "TEST");
            client.set_operation_timeout(None);
            let mut session =
                AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
            session.set_implicit_wait_timeout(Duration::MAX);

            let caller =
                session.evaluate_js_function(&mut client, "function() { return true; }", &[], true);
            let server = async {
                let eval = payload(&request(&mut peer).await);
                assert_eq!(eval["method"], "Automation.evaluateJavaScriptFunction");
                assert_eq!(eval["params"]["callbackTimeout"], u64::MAX);
                peer.write_all(&socket(
                    json!({"id": eval["id"], "result": {"result": "true"}}),
                ))
                .await
                .unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(caller, server)
            })
            .await
            .unwrap();
            assert_eq!(result.unwrap(), json!(true));
            assert!(client.is_usable());
            drop(client);
            let mut trailing = Vec::new();
            peer.read_to_end(&mut trailing).await.unwrap();
            assert!(trailing.is_empty());
        }
    }

    #[test]
    fn browsing_context_presentation_serializes_webkit_wire_values() {
        assert_eq!(
            serde_json::to_value(BrowsingContextPresentation::Window).unwrap(),
            json!("Window")
        );
        assert_eq!(
            serde_json::to_value(BrowsingContextPresentation::Tab).unwrap(),
            json!("Tab")
        );
    }

    #[test]
    fn page_load_deadline_tracks_timeout_and_preserves_zero_legacy_wait() {
        let mut session = AutomationSession::with_page("PID:42", "com.apple.mobilesafari", "S", 2);
        assert_eq!(
            session.page_load_deadline(),
            Duration::from_millis(3_000_000) + AUTOMATION_IPC_HEADROOM
        );
        session.set_page_load_timeout(Duration::from_millis(25));
        assert_eq!(
            session.page_load_deadline(),
            Duration::from_millis(25) + AUTOMATION_IPC_HEADROOM
        );
        session.set_page_load_timeout(Duration::ZERO);
        assert_eq!(session.page_load_deadline(), Duration::from_secs(10));
        session.set_page_load_timeout(Duration::from_millis((1 << 53) - 1));
        assert_eq!(session.page_load_deadline(), AUTOMATION_MAX_LOCAL_DEADLINE);
        session.set_page_load_timeout(Duration::MAX);
        assert_eq!(session.page_load_timeout_ms, u64::MAX);
        assert_eq!(session.page_load_deadline(), AUTOMATION_MAX_LOCAL_DEADLINE);

        assert_eq!(
            session.implicit_wait_deadline(true),
            Duration::from_secs(10)
        );
        session.set_implicit_wait_timeout(Duration::from_millis(25));
        assert_eq!(
            session.implicit_wait_deadline(false),
            Duration::from_secs(10)
        );
        assert_eq!(
            session.implicit_wait_deadline(true),
            Duration::from_millis(1_025) + AUTOMATION_IPC_HEADROOM
        );
        session.set_implicit_wait_timeout(Duration::from_millis((1 << 53) - 1));
        assert_eq!(
            session.implicit_wait_deadline(true),
            AUTOMATION_MAX_LOCAL_DEADLINE
        );
        session.set_implicit_wait_timeout(Duration::MAX);
        assert_eq!(session.implicit_wait_timeout_ms, u64::MAX);
        assert_eq!(
            session.implicit_wait_deadline(true),
            AUTOMATION_MAX_LOCAL_DEADLINE
        );
    }
}
