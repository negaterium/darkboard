//! Deterministic local app-server fixture for the Codex worker smoke.
//!
//! It speaks only the small JSON-RPC surface needed to exercise the real
//! worker's approval and interruption paths. It never accesses an account, network, workspace,
//! or shell command.

use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

const APPROVAL_ID: u64 = 900;
const THREAD_ID: &str = "fixture-thread";
const FLOOD_TURN_ID: &str = "fixture-flood";
const STOP_TURN_ID: &str = "fixture-stop";

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() != Some("app-server") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "codex fixture expects the app-server argument",
        ));
    }

    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let mut line = String::new();
    let mut turn_id = "fixture-turn";
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            let Some(id) = message.get("id").and_then(Value::as_u64) else {
                continue;
            };
            match method {
                "initialize" => respond(&mut output, id, json!({}))?,
                "account/read" => respond(
                    &mut output,
                    id,
                    json!({
                        "account": {
                            "type": "chatgpt",
                            "email": "fixture@example.test"
                        }
                    }),
                )?,
                "model/list" => respond(
                    &mut output,
                    id,
                    json!({
                        "data": [{
                            "model": "fixture-model",
                            "isDefault": true,
                            "supportedReasoningEfforts": [
                                {"reasoningEffort": "low"},
                                {"reasoningEffort": "high"}
                            ],
                            "defaultReasoningEffort": "low"
                        }]
                    }),
                )?,
                "account/login/start" => respond(
                    &mut output,
                    id,
                    json!({"authUrl": "https://fixture.invalid/login"}),
                )?,
                "thread/start" => respond(&mut output, id, json!({"thread": {"id": THREAD_ID}}))?,
                "turn/start" => {
                    turn_id = match message["params"]["input"][0]["text"].as_str() {
                        Some("Fixture transcript flood") => FLOOD_TURN_ID,
                        Some("Fixture stop test") => STOP_TURN_ID,
                        _ => "fixture-turn",
                    };
                    respond(&mut output, id, json!({"turn": {"id": turn_id}}))?;
                    notify(
                        &mut output,
                        "turn/started",
                        json!({"threadId": THREAD_ID, "turn": {"id": turn_id}}),
                    )?;
                    if turn_id == STOP_TURN_ID {
                        delta(&mut output, "Fixture waiting for Stop. ")?;
                    } else {
                        if turn_id == FLOOD_TURN_ID {
                            for index in 0..96 {
                                delta(&mut output, &format!("delta-{index:03} "))?;
                            }
                        }
                        request_approval(&mut output)?;
                    }
                }
                "turn/interrupt" => {
                    if message["params"]["threadId"].as_str() != Some(THREAD_ID)
                        || message["params"]["turnId"].as_str() != Some(turn_id)
                    {
                        rpc_error(&mut output, id, -32602, "fixture interrupt IDs differ")?;
                        continue;
                    }
                    respond(&mut output, id, json!({}))?;
                    if turn_id == STOP_TURN_ID {
                        delta(&mut output, "Fixture interrupt received.")?;
                    }
                    complete(&mut output, turn_id, "interrupted")?;
                }
                _ => rpc_error(&mut output, id, -32601, "fixture method unsupported")?,
            }
        } else if message.get("id").and_then(Value::as_u64) == Some(APPROVAL_ID) {
            let text = match message["result"]["decision"].as_str() {
                Some("decline") => "Fixture approval declined.",
                Some("accept") if turn_id != FLOOD_TURN_ID => "Fixture approval accepted.",
                _ => {
                    notify(
                        &mut output,
                        "error",
                        json!({"error": {"message": "fixture expected an explicit decline"}}),
                    )?;
                    continue;
                }
            };
            delta(&mut output, text)?;
            complete(&mut output, turn_id, "completed")?;
        }
    }
    Ok(())
}

fn respond(output: &mut impl Write, id: u64, result: Value) -> io::Result<()> {
    write_message(output, json!({"id": id, "result": result}))
}

fn notify(output: &mut impl Write, method: &str, params: Value) -> io::Result<()> {
    write_message(output, json!({"method": method, "params": params}))
}

fn rpc_error(output: &mut impl Write, id: u64, code: i64, message: &str) -> io::Result<()> {
    write_message(
        output,
        json!({"id": id, "error": {"code": code, "message": message}}),
    )
}

fn delta(output: &mut impl Write, text: &str) -> io::Result<()> {
    notify(
        output,
        "item/agentMessage/delta",
        json!({"threadId": THREAD_ID, "delta": text}),
    )
}

fn complete(output: &mut impl Write, turn_id: &str, status: &str) -> io::Result<()> {
    notify(
        output,
        "turn/completed",
        json!({"threadId": THREAD_ID, "turn": {"id": turn_id, "status": status}}),
    )
}

fn request_approval(output: &mut impl Write) -> io::Result<()> {
    write_message(
        output,
        json!({
            "id": APPROVAL_ID,
            "method": "item/commandExecution/requestApproval",
            "params": {"command": "fixture-safe-action"}
        }),
    )
}

fn write_message(output: &mut impl Write, message: Value) -> io::Result<()> {
    writeln!(output, "{message}")?;
    output.flush()
}
