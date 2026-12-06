//! Bounded, read-only local-model tools.
//!
//! Tool execution is deliberately limited to snapshots already captured by
//! Darkboard and note titles supplied by the UI. No filesystem, shell,
//! network, or background work is exposed through this module.

use serde_json::{Value, json};

pub const MAX_TOOL_CALLS_PER_TURN: usize = 4;
pub const MAX_TOOL_TURNS: usize = 4;
pub const MAX_TOOL_ARGUMENT_BYTES: usize = 4 * 1024;
pub const MAX_TOOL_OUTPUT_BYTES: usize = 8 * 1024;
pub const MAX_TOOL_STATUS_BYTES: usize = 1_024;
const MAX_SNAPSHOT_INPUT_BYTES: usize = MAX_TOOL_OUTPUT_BYTES;
const MAX_NOTE_TITLE_BYTES: usize = 256;

#[derive(Clone, Debug, Default)]
pub struct ToolContext {
    pub hardware: Option<String>,
    pub home_lab: Option<String>,
    pub note_titles: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub fn definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "get_hardware_snapshot",
                "description": "Read the latest hardware snapshot already held by Darkboard. No refresh is started.",
                "parameters": empty_parameters(),
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_home_lab_status",
                "description": "Read the latest Home Lab reachability snapshot already held by Darkboard. No probe is started.",
                "parameters": empty_parameters(),
            }
        },
        {
            "type": "function",
            "function": {
                "name": "search_note_titles",
                "description": "Search already loaded note titles only. Note bodies and files are never searched.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "A short case-insensitive title query.",
                            "maxLength": 128,
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false,
                }
            }
        }
    ])
}

fn empty_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "required": [],
        "additionalProperties": false,
    })
}

pub fn execute(call: &ToolCall, context: &ToolContext) -> Result<String, String> {
    if call.arguments.len() > MAX_TOOL_ARGUMENT_BYTES {
        return Err("tool arguments exceed the 4 KiB limit".into());
    }
    let arguments = if call.arguments.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_str(&call.arguments)
            .map_err(|_| "tool arguments are not valid JSON".to_string())?
    };
    let object = arguments
        .as_object()
        .ok_or_else(|| "tool arguments must be a JSON object".to_string())?;

    let mut result = match call.name.as_str() {
        "get_hardware_snapshot" => {
            reject_unknown_keys(object, &[])?;
            match context.hardware.as_deref() {
                Some(snapshot) if !snapshot.trim().is_empty() => {
                    json!({
                        "status": "ok",
                        "source": "hardware",
                        "snapshot": truncate_utf8(snapshot, MAX_SNAPSHOT_INPUT_BYTES),
                    })
                }
                _ => json!({
                    "status": "unavailable",
                    "source": "hardware",
                    "message": "No cached hardware snapshot is available.",
                }),
            }
        }
        "get_home_lab_status" => {
            reject_unknown_keys(object, &[])?;
            match context.home_lab.as_deref() {
                Some(snapshot) if !snapshot.trim().is_empty() => {
                    json!({
                        "status": "ok",
                        "source": "home-lab",
                        "snapshot": truncate_utf8(snapshot, MAX_SNAPSHOT_INPUT_BYTES),
                    })
                }
                _ => json!({
                    "status": "unavailable",
                    "source": "home-lab",
                    "message": "No cached Home Lab snapshot is available.",
                }),
            }
        }
        "search_note_titles" => {
            reject_unknown_keys(object, &["query"])?;
            let query = object
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| "query must be a string".to_string())?;
            if query.len() > 128 || query.chars().any(char::is_control) {
                return Err(
                    "query must be at most 128 characters without control characters".into(),
                );
            }
            let needle = query.trim().to_lowercase();
            let matches = if needle.is_empty() {
                Vec::new()
            } else {
                context
                    .note_titles
                    .iter()
                    .filter(|title| title.to_lowercase().contains(&needle))
                    .take(16)
                    .map(|title| truncate_utf8(title, MAX_NOTE_TITLE_BYTES))
                    .collect::<Vec<_>>()
            };
            json!({"status": "ok", "query": query, "matches": matches})
        }
        _ => return Err("tool is not available".into()),
    };
    let mut encoded = serde_json::to_string(&result).map_err(|error| error.to_string())?;
    if encoded.len() > MAX_TOOL_OUTPUT_BYTES {
        let original_snapshot = result
            .get("snapshot")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(original_snapshot) = original_snapshot {
            let mut limit = original_snapshot.len();
            loop {
                result["snapshot"] = Value::String(truncate_utf8(&original_snapshot, limit));
                encoded = serde_json::to_string(&result).map_err(|error| error.to_string())?;
                if encoded.len() <= MAX_TOOL_OUTPUT_BYTES {
                    break;
                }
                if limit == 0 {
                    break;
                }
                limit = limit.saturating_mul(3) / 4;
            }
        }
    }
    if encoded.len() > MAX_TOOL_OUTPUT_BYTES {
        return Err("tool output exceeded the 8 KiB limit".into());
    }
    Ok(encoded)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn reject_unknown_keys(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), String> {
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("tool arguments contain an unsupported field".into());
    }
    Ok(())
}

pub fn bounded_status(value: &str) -> String {
    let mut status = value
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .collect::<String>();
    if status.len() > MAX_TOOL_STATUS_BYTES {
        status.truncate(status.floor_char_boundary(MAX_TOOL_STATUS_BYTES));
        status.push('…');
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_are_read_only_and_bounded() {
        let definitions = definitions();
        let tools = definitions.as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert!(
            tools
                .iter()
                .all(|tool| { tool["function"]["parameters"]["additionalProperties"] == false })
        );
    }

    #[test]
    fn snapshots_are_returned_without_refreshing() {
        let context = ToolContext {
            hardware: Some("GPU: RTX 5090".into()),
            home_lab: None,
            note_titles: vec![],
        };
        let call = ToolCall {
            id: "call-1".into(),
            name: "get_hardware_snapshot".into(),
            arguments: "{}".into(),
        };
        let output = execute(&call, &context).unwrap();
        assert!(output.contains("RTX 5090"));
        assert!(output.contains("\"status\":\"ok\""));
    }

    #[test]
    fn oversized_snapshots_are_clipped_to_the_output_budget() {
        let context = ToolContext {
            hardware: Some("GPU: ".to_string() + &"x".repeat(MAX_TOOL_OUTPUT_BYTES * 4)),
            ..ToolContext::default()
        };
        let call = ToolCall {
            id: "call-large".into(),
            name: "get_hardware_snapshot".into(),
            arguments: "{}".into(),
        };
        let output = execute(&call, &context).unwrap();
        assert!(output.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(output.contains("GPU: "));
    }

    #[test]
    fn note_search_uses_titles_only_and_bounds_results() {
        let context = ToolContext {
            note_titles: vec!["Project plan".into(), "Private secret body".into()],
            ..ToolContext::default()
        };
        let call = ToolCall {
            id: "call-2".into(),
            name: "search_note_titles".into(),
            arguments: r#"{"query":"project"}"#.into(),
        };
        let output = execute(&call, &context).unwrap();
        assert!(output.contains("Project plan"));
        assert!(!output.contains("body"));
    }

    #[test]
    fn invalid_arguments_are_rejected_without_side_effects() {
        let context = ToolContext::default();
        let call = ToolCall {
            id: "call-3".into(),
            name: "search_note_titles".into(),
            arguments: r#"{"query":7}"#.into(),
        };
        assert!(execute(&call, &context).is_err());
        let call = ToolCall {
            id: "call-4".into(),
            name: "get_hardware_snapshot".into(),
            arguments: r#"{"path":"C:\\"}"#.into(),
        };
        assert!(execute(&call, &context).is_err());
    }
}
