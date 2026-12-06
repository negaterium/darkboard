#![cfg(windows)]

use std::{thread, time::Duration};

use darkboard_poc::io_sampler::{IoTelemetryWorker, IoWorkerCommandError, IoWorkerEvent};

fn main() -> Result<(), String> {
    let worker = IoTelemetryWorker::start(100, 500)
        .map_err(|error| format!("I/O worker failed: {error}"))?;

    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(750));
    print_events("first", drain(&worker));

    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(750));
    print_events("second", drain(&worker));
    Ok(())
}

fn drain(worker: &IoTelemetryWorker) -> Vec<IoWorkerEvent> {
    let mut events = Vec::new();
    while let Some(event) = worker.try_recv() {
        events.push(event);
    }
    events
}

fn format_command_error(error: IoWorkerCommandError) -> String {
    format!("I/O worker command failed: {error:?}")
}

fn print_events(label: &str, events: Vec<IoWorkerEvent>) {
    for event in events {
        match event {
            IoWorkerEvent::Snapshot { snapshot, .. } => {
                println!(
                    "io-spike: {label} generation={} network={:?} rx={:?} tx={:?} disk={:?} read={:?} write={:?}",
                    snapshot.generation,
                    snapshot.network.status,
                    snapshot.network.first_per_second,
                    snapshot.network.second_per_second,
                    snapshot.disk.status,
                    snapshot.disk.first_per_second,
                    snapshot.disk.second_per_second,
                );
            }
            other => println!("io-spike: {label} event={other:?}"),
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("io-spike is Windows-only");
}
