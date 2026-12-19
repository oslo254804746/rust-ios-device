//! Diagnostic protocol failures, separate from explicitly requested runtime data.
use serde_json::{json, Value as JsonValue};

const MAX_DIAGNOSTIC_TEXT_BYTES: usize = 512;

// Only the top-level protocol failure is a diagnostic. Runtime results,
// exceptionDetails, console events and page data are explicitly requested
// debugger data and keep their protocol shape.
pub(super) fn diagnostic_cdp_response(mut message: JsonValue) -> JsonValue {
    struct ProtocolReplyError(JsonValue);
    impl std::fmt::Display for ProtocolReplyError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Display::fmt(&self.0, f)
        }
    }
    impl std::fmt::Debug for ProtocolReplyError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Display::fmt(&ios_core::redaction::diagnostic_error(self), f)
        }
    }
    impl std::error::Error for ProtocolReplyError {}
    if let Some(object) = message.as_object_mut() {
        let already_enabled = object.get("id").is_some()
            && object
                .get("error")
                .and_then(|err| err.get("message"))
                .and_then(JsonValue::as_str)
                .is_some_and(|msg| msg.to_ascii_lowercase().ends_with("domain already enabled"));
        if already_enabled {
            object.remove("error");
            object.insert("result".into(), json!({}));
            return message;
        }
        if let Some(error) = object.remove("error") {
            let code = error
                .get("code")
                .and_then(JsonValue::as_i64)
                .unwrap_or(-32000);
            let reply_error = ProtocolReplyError(error.clone());
            let diag = ios_core::redaction::diagnostic_error(&reply_error);
            let safe_message = error
                .get("message")
                .and_then(JsonValue::as_str)
                .and_then(sanitize_protocol_error_text);
            let formatted_message = match safe_message {
                Some(detail) => format!("WebInspector protocol request failed: {diag}: {detail}"),
                None => format!("WebInspector protocol request failed: {diag}"),
            };
            let mut sanitized_error = json!({
                "code": code,
                "message": formatted_message,
            });
            if let Some(data) = sanitize_protocol_error_data(error.get("data")) {
                sanitized_error["data"] = JsonValue::String(data);
            }
            object.insert("error".into(), sanitized_error);
        }
    }
    message
}

fn sanitize_protocol_error_data(data: Option<&JsonValue>) -> Option<String> {
    let data = data?;
    match data {
        JsonValue::String(text) => sanitize_protocol_error_text(text),
        JsonValue::Array(entries) => {
            let mut details = Vec::new();
            let mut used = 0usize;
            for entry in entries {
                let Some(raw) = entry.get("message").and_then(JsonValue::as_str) else {
                    continue;
                };
                let Some(clean) = sanitize_protocol_error_text(raw) else {
                    continue;
                };
                let sep = if details.is_empty() { 0 } else { 2 };
                if used + sep + clean.len() > MAX_DIAGNOSTIC_TEXT_BYTES {
                    break;
                }
                used += sep + clean.len();
                details.push(clean);
            }
            (!details.is_empty()).then(|| details.join("; "))
        }
        _ => None,
    }
}

/// Strictly allowlist known WebKit/CDP protocol error templates so device
/// secrets, URLs, paths, or private payloads can never leak through diagnostics.
fn sanitize_protocol_error_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DIAGNOSTIC_TEXT_BYTES {
        return None;
    }
    if !trimmed.is_ascii() || trimmed.chars().any(|ch| ch.is_control()) {
        return None;
    }
    const EXACT: &[&str] = &[
        "Method not found",
        "Domain not found",
        "Invalid params",
        "Invalid request",
        "Internal error",
        "Parse error",
        "Protocol error",
        "Not implemented",
        "Not supported",
        "No node with given id found",
        "No node found at given location",
        "Could not find object with given id",
        "Object id doesn't reference a Node",
        "No resource with given URL found",
        "No frame for given id found",
        "Request with the provided id does not exist",
        "Session with given id not found",
        "Target not found",
        "Cannot find context with specified id",
        "Execution context was destroyed",
        "Debugger is not enabled",
        "Can only perform operation while paused",
        "DOM agent is not enabled",
        "CSS agent is not enabled",
        "Network agent is not enabled",
        "Page agent is not enabled",
        "Runtime agent is not enabled",
        "Inspector agent is not enabled",
        "Debugger agent is not enabled",
        "Console agent is not enabled",
    ];
    if EXACT.contains(&trimmed) {
        return Some(trimmed.to_string());
    }
    const QUOTED_PATTERNS: &[(&str, &str)] = &[
        ("'", "' was not found"),
        ("'", "' domain was not found"),
        ("'", "' domain not found"),
        ("'", "' domain already enabled"),
        ("Some arguments of method '", "' can't be processed"),
        ("Missing required parameter '", "'"),
        ("Unknown parameter '", "'"),
    ];
    for (prefix, suffix) in QUOTED_PATTERNS {
        if let Some(middle) = trimmed
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
        {
            if is_safe_protocol_ident(middle) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn is_safe_protocol_ident(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_already_enabled_reply_is_normalized_to_empty_result() {
        let raw = json!({
            "id": 9,
            "sessionId": "S-1",
            "error": { "code": -32000, "message": "'Runtime' domain already enabled" }
        });
        assert_eq!(
            diagnostic_cdp_response(raw),
            json!({ "id": 9, "sessionId": "S-1", "result": {} })
        );
    }

    #[test]
    fn preserves_allowlisted_webkit_message_and_flattens_array_data() {
        let raw = json!({
            "id": 10,
            "error": {
                "code": -32601,
                "message": "'CSS.enable' was not found",
                "data": [
                    { "message": "'CSS' domain was not found" },
                    { "message": "synthetic-private-token-payload" }
                ]
            }
        });
        let sanitized = diagnostic_cdp_response(raw);
        let msg = sanitized["error"]["message"].as_str().unwrap();
        assert!(msg.contains("WebInspector protocol request failed: operation error:"));
        assert!(msg.contains("'CSS.enable' was not found"));
        assert_eq!(sanitized["error"]["data"], "'CSS' domain was not found");
        assert!(!sanitized
            .to_string()
            .contains("synthetic-private-token-payload"));
    }

    #[test]
    fn redacts_unknown_error_message_and_drops_unsafe_data() {
        let secret = "synthetic-private-credential-token";
        let raw = json!({
            "id": 11,
            "error": {
                "code": -32000,
                "message": secret,
                "data": { "token": secret }
            }
        });
        let sanitized = diagnostic_cdp_response(raw);
        assert!(!sanitized.to_string().contains(secret));
        assert!(sanitized["error"]["message"]
            .as_str()
            .unwrap()
            .contains("WebInspector protocol request failed: operation error:"));
        assert!(sanitized["error"].get("data").is_none());
    }
}
