#![cfg(windows)]

use darkboard_poc::drive_sampler::{DriveWorker, DriveWorkerEvent};
use std::{
    thread,
    time::{Duration, Instant},
};

fn main() -> Result<(), String> {
    let worker = DriveWorker::start().map_err(|error| error.to_string())?;
    worker
        .request_poll()
        .map_err(|error| format!("drive request failed: {error:?}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = worker.try_recv() {
            match event {
                DriveWorkerEvent::Snapshot(drives) => {
                    println!(
                        "drive-live-spike: {}",
                        darkboard_poc::drive::status_label(&drives)
                    );
                    for row in darkboard_poc::drive::rows(&drives) {
                        println!("drive-live-spike: {row}");
                    }
                    return Ok(());
                }
                DriveWorkerEvent::Error(error) => return Err(error),
            }
        }
        if Instant::now() >= deadline {
            return Err("drive worker timed out after 5 seconds".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("drive-live-spike is Windows-only");
}
