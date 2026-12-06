//! One-shot Codex app-server discovery and turn smoke.
//!
//! Discovery is the default. `--turn` opts into a prompt and
//! `--fixture-regression` exercises a local transcript flood and Stop.

use darkboard_poc::{
    codex::CodexMode,
    codex_live::{CodexWorker, CodexWorkerEvent},
};
use std::{
    env,
    error::Error,
    fs, thread,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn Error>> {
    if env::args().any(|arg| arg == "--fixture-regression") {
        return fixture_regression();
    }
    let run_turn = std::env::args().skip(1).any(|arg| arg == "--turn");
    let run_approval = std::env::args().skip(1).any(|arg| arg == "--approval");
    let worker = CodexWorker::start()?;
    worker
        .request_connect()
        .map_err(|error| format!("connect request failed: {error:?}"))?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut model = None;
    let mut reasoning_seen_after_model = false;
    let mut prompt_sent = false;
    let mut turn_started = false;
    let mut approval_seen = false;

    while Instant::now() < deadline {
        if let Some(event) = worker.try_recv() {
            match event {
                CodexWorkerEvent::Status(status) => println!("status={status}"),
                CodexWorkerEvent::TurnCompleted => println!("turn_completed_event=true"),
                CodexWorkerEvent::Connected(connected) => println!("connected={connected}"),
                CodexWorkerEvent::Model(value) => {
                    println!("model={value}");
                    model = Some(value);
                    if run_turn && !prompt_sent {
                        worker
                            .request_prompt(
                                if run_approval {
                                    "Run the harmless command `ver` and report its first line."
                                } else {
                                    "Reply with exactly OK."
                                },
                                if run_approval {
                                    CodexMode::Task
                                } else {
                                    CodexMode::Ask
                                },
                                std::env::current_dir()?,
                                "default",
                            )
                            .map_err(|error| format!("prompt request failed: {error:?}"))?;
                        prompt_sent = true;
                    }
                }
                CodexWorkerEvent::ReasoningOptions { options, default } => {
                    println!("reasoning={:?} default={:?}", options, default);
                    if model.is_some() {
                        reasoning_seen_after_model = true;
                    }
                }
                CodexWorkerEvent::LoginUrl(_) => println!("login_url_received=true"),
                CodexWorkerEvent::Error(error) => return Err(error.into()),
                CodexWorkerEvent::Approval { detail, .. } => {
                    println!("approval_seen=true detail={detail}");
                    approval_seen = true;
                    worker
                        .request_approval(false)
                        .map_err(|error| format!("approval response failed: {error:?}"))?;
                }
                CodexWorkerEvent::Busy(busy) => {
                    if prompt_sent {
                        turn_started |= busy;
                        if turn_started && !busy {
                            if run_approval && !approval_seen {
                                return Err(
                                    "approval probe completed without an approval request".into()
                                );
                            }
                            println!("turn_complete=true");
                            return Ok(());
                        }
                    }
                }
                CodexWorkerEvent::Transcript(_)
                | CodexWorkerEvent::Models(_)
                | CodexWorkerEvent::History { .. } => {}
            }
        } else {
            thread::sleep(Duration::from_millis(20));
        }

        if !run_turn && model.is_some() && reasoning_seen_after_model {
            return Ok(());
        }
    }

    Err("Codex discovery timed out after 12 seconds".into())
}

fn fixture_regression() -> Result<(), Box<dyn Error>> {
    let configured = env::var("DARKBOARD_CODEX_EXECUTABLE")?;
    let fixture =
        env::current_exe()?.with_file_name(format!("codex-fixture{}", env::consts::EXE_SUFFIX));
    if fs::canonicalize(configured.trim())? != fs::canonicalize(fixture)? {
        return Err("--fixture-regression requires DARKBOARD_CODEX_EXECUTABLE to name the sibling codex-fixture binary".into());
    }

    let worker = CodexWorker::start()?;
    worker
        .request_connect()
        .map_err(|error| format!("fixture connect request failed: {error:?}"))?;
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let CodexWorkerEvent::Model(model) = next_fixture_event(&worker, deadline, "discovery")?
        {
            if model != "fixture-model" {
                return Err(format!("expected fixture-model, received {model}").into());
            }
            println!("model={model}");
            break;
        }
    }

    let workspace = env::current_dir()?;
    worker
        .request_prompt(
            "Fixture transcript flood",
            CodexMode::Task,
            workspace.clone(),
            "default",
        )
        .map_err(|error| format!("fixture flood request failed: {error:?}"))?;
    // The fixture sends 96 deltas and the approval without waiting for the
    // spike to drain the worker, overflowing the old 64-event queue.
    thread::sleep(Duration::from_millis(500));
    let mut expected = (0..96)
        .map(|index| format!("delta-{index:03} "))
        .collect::<String>();
    let mut flood_seen = false;
    let mut approval_seen = false;
    while !(flood_seen && approval_seen) {
        match next_fixture_event(&worker, deadline, "flood transcript and approval")? {
            CodexWorkerEvent::Transcript(entries) => {
                flood_seen = entries
                    .last()
                    .is_some_and(|entry| !entry.user && entry.body == expected);
            }
            CodexWorkerEvent::Approval { detail, .. } if detail.contains("fixture-safe-action") => {
                approval_seen = true;
                println!("approval_seen=true detail={detail}");
            }
            _ => {}
        }
    }
    worker
        .request_approval(false)
        .map_err(|error| format!("fixture decline request failed: {error:?}"))?;

    expected.push_str("Fixture approval declined.");
    wait_for_fixture_idle(&worker, deadline, &expected, false)?;
    println!("flood_deltas=96 final_transcript_verified=true decline_verified=true turn_idle=true");

    worker
        .request_prompt("Fixture stop test", CodexMode::Ask, workspace, "default")
        .map_err(|error| format!("fixture Stop prompt failed: {error:?}"))?;
    loop {
        if let CodexWorkerEvent::Transcript(entries) =
            next_fixture_event(&worker, deadline, "Stop readiness")?
            && entries
                .last()
                .is_some_and(|entry| !entry.user && entry.body == "Fixture waiting for Stop. ")
        {
            break;
        }
    }
    worker
        .request_stop()
        .map_err(|error| format!("fixture Stop request failed: {error:?}"))?;
    wait_for_fixture_idle(
        &worker,
        deadline,
        "Fixture waiting for Stop. Fixture interrupt received.",
        true,
    )?;
    println!("stop_interrupt_verified=true stop_idle=true");
    Ok(())
}

fn next_fixture_event(
    worker: &CodexWorker,
    deadline: Instant,
    phase: &str,
) -> Result<CodexWorkerEvent, Box<dyn Error>> {
    while Instant::now() < deadline {
        match worker.try_recv() {
            Some(CodexWorkerEvent::Error(error)) => return Err(error.into()),
            Some(event) => return Ok(event),
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
    Err(format!("Codex fixture timed out waiting for {phase}").into())
}

fn wait_for_fixture_idle(
    worker: &CodexWorker,
    deadline: Instant,
    expected: &str,
    interrupted: bool,
) -> Result<(), Box<dyn Error>> {
    let mut transcript_seen = false;
    let mut idle_seen = false;
    let mut outcome_seen = false;
    let phase = if interrupted {
        "interrupted transcript and idle"
    } else {
        "declined transcript and idle"
    };
    while !(transcript_seen && idle_seen && outcome_seen) {
        match next_fixture_event(worker, deadline, phase)? {
            CodexWorkerEvent::Transcript(entries) => {
                transcript_seen = entries
                    .last()
                    .is_some_and(|entry| !entry.user && entry.body == expected);
            }
            CodexWorkerEvent::Busy(busy) => idle_seen = !busy,
            CodexWorkerEvent::Status(status) if interrupted && status == "Codex · stopped" => {
                outcome_seen = true;
            }
            CodexWorkerEvent::TurnCompleted if !interrupted => outcome_seen = true,
            _ => {}
        }
    }
    Ok(())
}
