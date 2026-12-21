//! Reusable selection, discovery deadlines and runtime value interpretation.
//! Supplied client/snapshots only; no device dialing or HTTP ownership.
use super::diagnostics::diagnostic_cdp_response;
use super::PAGE_DISCOVERY_IDLE;
use anyhow::{anyhow, Context, Result};
use ios_core::device::ServiceStream;
use ios_core::webinspector::{
    ApplicationPage, Page, WebInspectorClient, WebInspectorError, WirType,
};
use serde_json::{json, Value as JsonValue};
use std::time::Duration;
use tokio::time::Instant;

/// `InspectorSession::send_command_and_wait` returns the command's `result`
/// object, while a few older/fake transports hand the extra `result` wrapper
/// through. Accept both shapes at the CLI boundary.
pub(super) fn runtime_remote_object(response: &JsonValue) -> Option<&JsonValue> {
    response
        .pointer("/result/result")
        .or_else(|| response.pointer("/result"))
}

pub(super) fn runtime_evaluation_error(response: &JsonValue) -> Option<String> {
    if response.get("error").is_some() {
        return diagnostic_cdp_response(response.clone())
            .pointer("/error/message")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
    }
    let exception = response
        .get("exceptionDetails")
        .or_else(|| response.pointer("/result/exceptionDetails"));
    if let Some(exception) = exception {
        return Some(
            exception
                .get("text")
                .and_then(JsonValue::as_str)
                .or_else(|| {
                    exception
                        .pointer("/exception/description")
                        .and_then(JsonValue::as_str)
                })
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| exception.to_string()),
        );
    }
    let was_thrown = response
        .get("wasThrown")
        .and_then(JsonValue::as_bool)
        .or_else(|| {
            response
                .pointer("/result/wasThrown")
                .and_then(JsonValue::as_bool)
        })
        .unwrap_or(false);
    let remote = runtime_remote_object(response);
    if was_thrown {
        return Some(match remote {
            Some(remote) => format_thrown_remote_object(remote),
            None => "JavaScript exception thrown".to_string(),
        });
    }
    let remote = remote?;
    if remote.get("subtype").and_then(JsonValue::as_str) == Some("error") {
        return Some(
            remote
                .get("description")
                .and_then(JsonValue::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| remote.to_string()),
        );
    }
    None
}

fn format_thrown_remote_object(remote: &JsonValue) -> String {
    if let Some(description) = remote.get("description").and_then(JsonValue::as_str) {
        return description.to_string();
    }
    if let Some(value) = remote.get("value") {
        return value
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| value.to_string());
    }
    if let Some(unserializable) = remote
        .get("unserializableValue")
        .and_then(JsonValue::as_str)
    {
        return unserializable.to_string();
    }
    if remote.get("type").and_then(JsonValue::as_str) == Some("undefined") {
        return "undefined".to_string();
    }
    remote.to_string()
}

fn select_inspectable_page(
    client: &WebInspectorClient<ServiceStream>,
    page_id: Option<&str>,
    bundle_id: Option<&str>,
) -> Result<(String, Page)> {
    select_inspectable_page_from_pages(&client.open_pages_snapshot(), page_id, bundle_id)
}

pub(super) fn remaining_webinspector_time(
    deadline: Instant,
    timeout: Duration,
) -> Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return Err(
            anyhow::Error::new(WebInspectorError::Timeout(timeout)).context(format!(
                "webinspector operation timed out after {timeout:?}"
            )),
        );
    }
    Ok(deadline.duration_since(now))
}

pub(super) async fn wait_for_application(
    client: &mut WebInspectorClient<ServiceStream>,
    bundle_id: &str,
    deadline: Instant,
    timeout: Duration,
) -> Result<ios_core::webinspector::Application> {
    loop {
        if let Some(application) = client.application_by_bundle(bundle_id).cloned() {
            return Ok(application);
        }
        request_connected_applications_with_deadline(client, deadline, timeout).await?;
        loop {
            if let Some(application) = client.application_by_bundle(bundle_id).cloned() {
                return Ok(application);
            }
            let wait = remaining_webinspector_time(deadline, timeout)?.min(PAGE_DISCOVERY_IDLE);
            match client.next_event_with_timeout(wait).await {
                Ok(_) => continue,
                Err(error) if error.timeout_duration().is_some() && client.is_usable() => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

pub(super) async fn wait_for_inspectable_page(
    client: &mut WebInspectorClient<ServiceStream>,
    page_id: Option<&str>,
    bundle_id: Option<&str>,
    deadline: Instant,
    timeout: Duration,
) -> Result<(String, Page)> {
    loop {
        if let Ok(page) = select_inspectable_page(client, page_id, bundle_id) {
            return Ok(page);
        }
        request_connected_applications_with_deadline(client, deadline, timeout).await?;
        loop {
            if let Ok(page) = select_inspectable_page(client, page_id, bundle_id) {
                return Ok(page);
            }
            let wait = remaining_webinspector_time(deadline, timeout)?.min(PAGE_DISCOVERY_IDLE);
            match client.next_event_with_timeout(wait).await {
                Ok(_) => continue,
                Err(error) if error.timeout_duration().is_some() && client.is_usable() => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn select_inspectable_page_from_pages(
    pages: &[ApplicationPage],
    page_id: Option<&str>,
    bundle_id: Option<&str>,
) -> Result<(String, Page)> {
    // Match go-ios's selector precedence: an explicit page key is a stable
    // identity and wins before the optional bundle filter is considered.
    if let Some(page_id) = page_id {
        if let Some(candidate) = pages.iter().find(|candidate| {
            page_matches_selector(&candidate.page, page_id)
                && is_inspectable_page_type(&candidate.page.page_type)
        }) {
            return Ok((candidate.application.id.clone(), candidate.page.clone()));
        }
    }
    let mut candidates = pages
        .iter()
        .filter(|candidate| is_inspectable_page_type(&candidate.page.page_type))
        .filter(|_| page_id.is_none())
        .filter(|candidate| {
            bundle_id.map_or(true, |bundle| {
                candidate.application.bundle_identifier == bundle
            })
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        let page = page_id.map(|id| format!(" page {id}")).unwrap_or_default();
        let bundle = bundle_id
            .map(|id| format!(" for bundle '{id}'"))
            .unwrap_or_default();
        return Err(anyhow!(
            "no inspectable WebInspector page found{page}{bundle}"
        ));
    }
    let candidate = candidates.remove(0);
    Ok((candidate.application.id.clone(), candidate.page.clone()))
}

async fn request_connected_applications_with_deadline(
    client: &mut WebInspectorClient<ServiceStream>,
    deadline: Instant,
    timeout: Duration,
) -> Result<()> {
    let remaining = remaining_webinspector_time(deadline, timeout)?;
    tokio::time::timeout(remaining, client.request_connected_applications())
        .await
        .with_context(|| {
            format!("webinspector application-list request timed out after {timeout:?}")
        })??;
    Ok(())
}

pub(super) fn page_type_name(page_type: &WirType) -> String {
    serde_json::to_string(page_type)
        .unwrap_or_else(|_| "\"unknown\"".to_string())
        .trim_matches('"')
        .to_string()
}

pub(super) fn is_inspectable_page_type(page_type: &WirType) -> bool {
    matches!(
        page_type,
        WirType::Web | WirType::WebPage | WirType::JavaScript
    )
}

pub(super) fn page_matches_selector(page: &Page, selector: &str) -> bool {
    page.listing_key == selector || page.id.to_string() == selector
}

/// A page number is only unique within its owning WebInspector application.
/// Qualify the CDP target ID so JS contexts/pages from different apps cannot
/// collide; bare selectors remain accepted by the CLI for compatibility.
pub(super) fn page_target_id(application_id: &str, page: &Page) -> String {
    format!("{application_id}:{}", page.listing_key)
}

pub(super) fn find_page_by_id(
    client: &WebInspectorClient<ServiceStream>,
    page_id: &str,
) -> Result<(String, Page)> {
    find_page_in_snapshot(&client.open_pages_snapshot(), page_id)
}

pub(super) fn find_page_in_snapshot(
    pages: &[ApplicationPage],
    page_id: &str,
) -> Result<(String, Page)> {
    if let Some((application_id, page_key)) = page_id.rsplit_once(':') {
        if let Some(page) = pages.iter().find(|candidate| {
            candidate.application.id == application_id
                && is_inspectable_page_type(&candidate.page.page_type)
                && candidate.page.listing_key == page_key
        }) {
            return Ok((page.application.id.clone(), page.page.clone()));
        }
    }
    for page in pages {
        if is_inspectable_page_type(&page.page.page_type)
            && page_matches_selector(&page.page, page_id)
        {
            return Ok((page.application.id.clone(), page.page.clone()));
        }
    }
    Err(anyhow!("inspectable page {page_id} not found"))
}

pub(super) fn runtime_evaluate_params_with_return_by_value(
    expression: &str,
    return_by_value: bool,
) -> JsonValue {
    json!({
        "expression": expression,
        "objectGroup": "console",
        "includeCommandLineAPI": true,
        "doNotPauseOnExceptionsAndMuteConsole": false,
        "silent": false,
        "returnByValue": return_by_value,
        "generatePreview": true,
        "userGesture": true,
        "awaitPromise": false,
        "replMode": true,
        "allowUnsafeEvalBlockedByCSP": false
    })
}

pub(super) fn runtime_evaluate_params(expression: &str) -> JsonValue {
    runtime_evaluate_params_with_return_by_value(expression, true)
}

pub(super) fn runtime_await_promise_params(promise_object_id: &str) -> JsonValue {
    json!({
        "promiseObjectId": promise_object_id,
        "returnByValue": true,
        "generatePreview": true
    })
}

pub(super) fn duration_from_secs(seconds: f64) -> Result<Duration> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(crate::output::input_decision(
            "--timeout must be a finite non-negative number",
        ));
    }
    Duration::try_from_secs_f64(seconds.max(0.1))
        .map_err(|error| crate::output::input_error("--timeout is too large", error))
}

pub(super) fn webinspector_deadline(timeout: Duration) -> Result<Instant> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| crate::output::input_decision("--timeout is too large for the system clock"))
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn cli_native_sources_duration_distinguishes_native_overflow_from_guards() {
        use std::error::Error;
        let error = super::duration_from_secs(f64::MAX).unwrap_err();
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::InvalidInput
        );
        assert!(error
            .chain()
            .any(|source| source.is::<std::time::TryFromFloatSecsError>()));
        for seconds in [f64::NAN, f64::INFINITY, -1.0] {
            let error = super::duration_from_secs(seconds).unwrap_err();
            assert_eq!(
                ios_core::classify_error(error.as_ref()),
                ios_core::ErrorClass::InvalidInput
            );
            assert!(error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .source()
                .is_none());
        }
        assert_eq!(
            super::duration_from_secs(0.0).unwrap(),
            std::time::Duration::from_millis(100)
        );
    }
    use super::*;
    use ios_core::webinspector::{Application, AutomationAvailability};

    #[test]
    fn page_selection_honors_page_and_bundle_filters() {
        let application = |id: &str, bundle: &str| Application {
            id: id.into(),
            bundle_identifier: bundle.into(),
            pid: 42,
            name: bundle.into(),
            availability: AutomationAvailability::Available,
            is_active: true,
            is_proxy: false,
            is_ready: true,
            host_application_identifier: None,
        };
        let pages = vec![
            ApplicationPage {
                application: application("PID:42", "com.example.one"),
                page: Page {
                    id: 1,
                    listing_key: "1".into(),
                    page_type: WirType::WebPage,
                    title: Some("first".into()),
                    url: Some("https://one.example".into()),
                    automation_is_paired: None,
                    automation_name: None,
                    automation_version: None,
                    automation_session_id: None,
                    automation_connection_id: None,
                },
            },
            ApplicationPage {
                application: application("PID:43", "com.example.two"),
                page: Page {
                    id: 2,
                    listing_key: "tab-two".into(),
                    page_type: WirType::JavaScript,
                    title: Some("second".into()),
                    url: Some("https://two.example".into()),
                    automation_is_paired: None,
                    automation_name: None,
                    automation_version: None,
                    automation_session_id: None,
                    automation_connection_id: None,
                },
            },
        ];
        let (application_id, page) =
            select_inspectable_page_from_pages(&pages, Some("tab-two"), Some("com.example.two"))
                .expect("matching page should be selected");
        assert_eq!(application_id, "PID:43");
        assert_eq!(page.id, 2);
        let (application_id, page) =
            select_inspectable_page_from_pages(&pages, Some("tab-two"), Some("com.example.other"))
                .expect("an explicit page id takes precedence over bundle filtering");
        assert_eq!(application_id, "PID:43");
        assert_eq!(page.id, 2);
        assert!(select_inspectable_page_from_pages(&pages, Some("99"), None).is_err());
    }
    #[test]
    fn shell_protocol_failure_is_safe_while_requested_js_exception_keeps_its_value() {
        let secret = "synthetic-private-credential-device-data";
        let response =
            json!({"id": 1, "error": {"code": -32000, "message": secret, "data": secret}});
        assert!(response.to_string().contains(secret));
        let message = runtime_evaluation_error(&response).unwrap();
        assert!(!message.contains(secret));
        assert!(message.contains("WebInspector protocol request failed:"));
        let requested = json!({"result": {"exceptionDetails": {"text": secret}}});
        assert_eq!(
            runtime_evaluation_error(&requested).as_deref(),
            Some(secret)
        );
    }

    #[test]
    fn duration_rejects_non_finite_and_overflowing_timeouts() {
        assert_eq!(duration_from_secs(0.0).unwrap(), Duration::from_millis(100));
        assert!(duration_from_secs(-1.0).is_err());
        assert!(duration_from_secs(f64::NAN).is_err());
        assert!(duration_from_secs(f64::INFINITY).is_err());
        assert!(duration_from_secs(f64::MAX).is_err());
    }

    #[test]
    fn deadline_rejects_system_clock_overflow() {
        assert!(webinspector_deadline(Duration::from_secs(u64::MAX)).is_err());
    }

    #[test]
    fn expired_operation_budget_keeps_typed_timeout_and_existing_context() {
        let timeout = Duration::from_secs(3);
        let error = remaining_webinspector_time(Instant::now(), timeout).unwrap_err();
        assert_eq!(
            error.to_string(),
            "webinspector operation timed out after 3s"
        );
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        assert!(error.chain().any(|source| {
            matches!(source.downcast_ref::<WebInspectorError>(), Some(WebInspectorError::Timeout(value)) if *value == timeout)
        }));
    }

    #[tokio::test]
    async fn blocked_application_list_write_keeps_actual_elapsed_source() {
        // Retain the owned peer without draining it: the bounded duplex makes
        // the actual client request wait on a write, without dialing a device.
        let (stream, _peer) = tokio::io::duplex(8);
        let stream: ServiceStream = Box::new(stream);
        let mut client = WebInspectorClient::new(stream);
        let timeout = Duration::from_millis(20);
        let error = request_connected_applications_with_deadline(
            &mut client,
            Instant::now() + timeout,
            timeout,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "webinspector application-list request timed out after 20ms"
        );
        assert_eq!(
            ios_core::classify_error(error.as_ref()),
            ios_core::ErrorClass::Timeout
        );
        assert!(error
            .chain()
            .any(|source| source.is::<tokio::time::error::Elapsed>()));
    }

    #[test]
    fn runtime_evaluate_params_omits_hardcoded_unique_context_id() {
        let params = runtime_evaluate_params("1 + 1");
        assert!(params.get("uniqueContextId").is_none());
        assert_eq!(params["expression"], "1 + 1");
        assert_eq!(params["returnByValue"], true);

        let awaited = runtime_evaluate_params_with_return_by_value("async_expr", false);
        assert!(awaited.get("uniqueContextId").is_none());
        assert_eq!(awaited["expression"], "async_expr");
        assert_eq!(awaited["returnByValue"], false);
        assert_eq!(awaited["generatePreview"], true);
        assert_eq!(awaited["objectGroup"], "console");

        let settle = runtime_await_promise_params("promise-1");
        assert_eq!(
            settle,
            json!({
                "promiseObjectId": "promise-1",
                "returnByValue": true,
                "generatePreview": true
            })
        );
    }

    #[test]
    fn runtime_evaluation_errors_cover_was_thrown_primitives_and_objects() {
        let thrown_string = json!({
            "wasThrown": true,
            "result": {"type": "string", "value": "bad input"}
        });
        assert_eq!(
            runtime_evaluation_error(&thrown_string).as_deref(),
            Some("bad input")
        );

        let thrown_number = json!({
            "result": {
                "wasThrown": true,
                "result": {"type": "number", "value": 404}
            }
        });
        assert_eq!(
            runtime_evaluation_error(&thrown_number).as_deref(),
            Some("404")
        );

        let thrown_object = json!({
            "wasThrown": true,
            "result": {"type": "object", "value": {"code": "E_FAIL"}}
        });
        assert_eq!(
            runtime_evaluation_error(&thrown_object).as_deref(),
            Some(r#"{"code":"E_FAIL"}"#)
        );

        let thrown_undefined = json!({
            "wasThrown": true,
            "result": {"type": "undefined"}
        });
        assert_eq!(
            runtime_evaluation_error(&thrown_undefined).as_deref(),
            Some("undefined")
        );

        let thrown_bare = json!({"wasThrown": true});
        assert_eq!(
            runtime_evaluation_error(&thrown_bare).as_deref(),
            Some("JavaScript exception thrown")
        );
    }

    #[test]
    fn runtime_evaluation_errors_cover_subtype_and_exception_details() {
        let subtype = json!({
            "result": {"type": "object", "subtype": "error", "description": "boom"}
        });
        assert_eq!(runtime_evaluation_error(&subtype).as_deref(), Some("boom"));

        let exception = json!({
            "result": {"type": "undefined"},
            "exceptionDetails": {"text": "syntax error"}
        });
        assert_eq!(
            runtime_evaluation_error(&exception).as_deref(),
            Some("syntax error")
        );

        let nested = json!({"result": {"result": {"value": "legacy"}}});
        assert_eq!(
            runtime_remote_object(&nested)
                .and_then(|value| value.get("value"))
                .and_then(JsonValue::as_str),
            Some("legacy")
        );
    }
}
