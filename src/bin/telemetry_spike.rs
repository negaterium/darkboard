#![cfg(windows)]

use std::{
    thread,
    time::{Duration, Instant},
};

use darkboard_poc::system_telemetry::{
    SystemTelemetryWorker, TelemetryWorkerEvent, WorkerCommandError,
};

fn main() -> Result<(), String> {
    let worker = SystemTelemetryWorker::start("C:\\", 100, 5_000)
        .map_err(|error| format!("telemetry worker failed: {error}"))?;
    let first = poll(&worker)?;
    thread::sleep(Duration::from_millis(150));
    let second = poll(&worker)?;
    println!("telemetry-spike: first={first:?}");
    println!("telemetry-spike: second={second:?}");
    Ok(())
}

fn poll(worker: &SystemTelemetryWorker) -> Result<TelemetryWorkerEvent, String> {
    worker.request_poll(true).map_err(format_command_error)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(event) = worker.try_recv() {
            return match event {
                TelemetryWorkerEvent::Snapshot { .. } => Ok(event),
                other => Err(format!(
                    "telemetry poll did not produce a snapshot: {other:?}"
                )),
            };
        }
        if Instant::now() >= deadline {
            return Err("telemetry worker did not respond within 10 seconds".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn format_command_error(error: WorkerCommandError) -> String {
    format!("telemetry worker command failed: {error:?}")
}

#[cfg(not(windows))]
fn main() {
    eprintln!("telemetry-spike is Windows-only");
}
