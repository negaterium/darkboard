//! Platform-neutral Codex app-server protocol helpers.
//!
//! The live adapter keeps process, credentials, and JSON-RPC transport off the
//! Slint thread. This module only owns bounded text and message framing so the
//! UI can remain deterministic when the optional provider is disabled.

use serde_json::{Value, json};

pub const MAX_PROMPT_CHARS: usize = 16 * 1024;
pub const MAX_TRANSCRIPT_CHARS: usize = 64 * 1024;
pub const MAX_ERROR_CHARS: usize = 512;
pub const MAX_REASONING_CHARS: usize = 32;
pub const MAX_MODEL_CHARS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexMode {
    Ask,
    Task,
}

impl CodexMode {
    pub const fn sandbox(self) -> &'static str {
        match self {
            Self::Ask => "read-only",
            Self::Task => "workspace-write",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum InboundMessage {
    Response {
        id: u64,
        result: Option<Value>,
        error: Option<String>,
    },
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: u64,
        method: String,
        params: Value,
    },
}

pub fn parse_inbound(line: &str) -> Result<InboundMessage, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "Codex message must be an object".to_string())?;
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
        if let Some(id) = object.get("id").and_then(Value::as_u64) {
            return Ok(InboundMessage::Request {
                id,
                method: method.to_string(),
                params,
            });
        }
        return Ok(InboundMessage::Notification {
            method: method.to_string(),
            params,
        });
    }
    let id = object
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "Codex response has no numeric id".to_string())?;
    let error = object.get("error").map(error_text);
    Ok(InboundMessage::Response {
        id,
        result: object.get("result").cloned(),
        error,
    })
}

pub fn rpc_line(id: u64, method: &str, params: Value) -> String {
    let mut value = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    value
        .as_object_mut()
        .expect("JSON-RPC request is always an object")
        .insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    format!("{value}\n")
}

pub fn notification_line(method: &str, params: Value) -> String {
    format!("{}\n", json!({"method": method, "params": params}))
}

pub fn bound_prompt(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(bound_text(trimmed, MAX_PROMPT_CHARS))
}

pub fn bound_transcript(value: &str) -> String {
    bound_text(value, MAX_TRANSCRIPT_CHARS)
}

pub fn bound_reasoning(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("default") {
        return None;
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    Some(bound_text(value, MAX_REASONING_CHARS))
}

pub fn bound_model(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("default") {
        return None;
    }
    if !value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':')
    }) {
        return None;
    }
    Some(bound_text(value, MAX_MODEL_CHARS))
}

pub fn bound_error(value: &str) -> String {
    bound_text(value, MAX_ERROR_CHARS)
}

pub fn error_text(value: &Value) -> String {
    match value {
        Value::Object(object) => object
            .get("message")
            .or_else(|| object.get("error"))
            .map(error_text)
            .unwrap_or_else(|| value.to_string()),
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

fn bound_text(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        CodexMode, InboundMessage, bound_model, bound_prompt, bound_reasoning, bound_transcript,
        parse_inbound, rpc_line,
    };
    use serde_json::json;

    #[test]
    fn protocol_classifies_notifications_responses_and_requests() {
        assert_eq!(
            parse_inbound(r#"{"method":"item/agentMessage/delta","params":{"delta":"hi"}}"#),
            Ok(InboundMessage::Notification {
                method: "item/agentMessage/delta".to_string(),
                params: json!({"delta": "hi"}),
            })
        );
        assert!(matches!(
            parse_inbound(r#"{"id":4,"result":{"ok":true}}"#),
            Ok(InboundMessage::Response { id: 4, .. })
        ));
        assert!(matches!(
            parse_inbound(r#"{"id":7,"method":"approval","params":{}}"#),
            Ok(InboundMessage::Request { id: 7, .. })
        ));
    }

    #[test]
    fn framing_escapes_json_and_adds_newline() {
        let line = rpc_line(2, "thread/start", json!({"cwd": "C:\\work"}));
        assert!(line.ends_with('\n'));
        assert!(line.contains("\\\\work"));
    }

    #[test]
    fn bounds_keep_unicode_scalars_and_reject_empty_prompts() {
        assert_eq!(bound_prompt("  hello  "), Some("hello".to_string()));
        assert_eq!(bound_prompt("\n\t"), None);
        let long = "🙂".repeat(20_000);
        assert_eq!(bound_prompt(&long).unwrap().chars().count(), 16_384);
        assert_eq!(bound_transcript(&long).chars().count(), 20_000);
    }

    #[test]
    fn mode_maps_to_explicit_sandbox() {
        assert_eq!(CodexMode::Ask.sandbox(), "read-only");
        assert_eq!(CodexMode::Task.sandbox(), "workspace-write");
    }

    #[test]
    fn reasoning_tokens_are_bounded_and_safe() {
        assert_eq!(bound_reasoning("default"), None);
        assert_eq!(bound_reasoning(" xhigh "), Some("xhigh".to_string()));
        assert_eq!(bound_reasoning("max effort"), None);
    }

    #[test]
    fn model_tokens_accept_provider_ids_and_reject_injection() {
        assert_eq!(
            bound_model("gpt-5.6-luna"),
            Some("gpt-5.6-luna".to_string())
        );
        assert_eq!(bound_model("default"), None);
        assert_eq!(bound_model("model;rm"), None);
    }
}
