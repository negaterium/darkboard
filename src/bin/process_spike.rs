#![cfg(windows)]

use std::{thread, time::Duration};

use darkboard_poc::process_sampler::{
    ProcessTelemetryWorker, ProcessWorkerCommandError, ProcessWorkerEvent,
};

fn main() -> Result<(), String> {
    let worker = ProcessTelemetryWorker::start(128, 100, 500)
        .map_err(|error| format!("process worker failed: {error}"))?;
    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(250));
    print_events("first", drain(&worker));

    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(250));
    print_events("second", drain(&worker));
    Ok(())
}

fn drain(worker: &ProcessTelemetryWorker) -> Vec<ProcessWorkerEvent> {
    let mut events = Vec::new();
    while let Some(event) = worker.try_recv() {
        events.push(event);
    }
    events
}

fn format_command_error(error: ProcessWorkerCommandError) -> String {
    format!("process worker command failed: {error:?}")
}

fn print_events(label: &str, events: Vec<ProcessWorkerEvent>) {
    for event in events {
        match event {
            ProcessWorkerEvent::Snapshot { snapshot, .. } => {
                println!(
                    "process-spike: {label} status={:?} count={} inaccessible={} truncated={}",
                    snapshot.status,
                    snapshot.processes.len(),
                    snapshot.inaccessible_count,
                    snapshot.truncated
                );
                for process in snapshot.processes.iter().take(5) {
                    println!(
                        "process-spike: {label} top pid={} name={} cpu={:?} percent={:?} working_set={:?}",
                        process.pid,
                        process.name,
                        process.cpu.status,
                        process.cpu.percent,
                        process.working_set_bytes
                    );
                }
            }
            other => println!("process-spike: {label} event={other:?}"),
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("process-spike is Windows-only");
}
