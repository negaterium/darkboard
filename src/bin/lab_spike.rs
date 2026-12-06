//! Bounded configured Home Lab probe smoke.
//!
//! The binary intentionally reuses the same worker and configuration contract
//! as the dashboard, but exits after one result so CI and local validation do
//! not need to keep a UI process alive.

use darkboard_poc::lab::LabConfig;
use darkboard_poc::lab_live::{LabWorker, LabWorkerEvent};
use std::{
    env,
    error::Error,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn Error>> {
    let config_path = env::args().nth(1).map(PathBuf::from);
    let config = config_path
        .as_deref()
        .map(LabConfig::load_from)
        .unwrap_or_else(LabConfig::load);
    if config.services.is_empty() {
        return Err("Home Lab config has no services".into());
    }

    let worker = LabWorker::start()?;
    worker
        .request(config.services)
        .map_err(|error| format!("Home Lab request failed: {error:?}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = worker.try_recv() {
            match event {
                LabWorkerEvent::Snapshot(snapshot) => {
                    println!(
                        "status={} summary={}",
                        snapshot.status.label(),
                        snapshot.summary
                    );
                    for row in snapshot.rows {
                        println!("row={row}");
                    }
                    return if snapshot.status == darkboard_poc::lab::LabStatus::Online {
                        Ok(())
                    } else {
                        Err(format!("Home Lab probe status: {}", snapshot.status.label()).into())
                    };
                }
                LabWorkerEvent::Error(message) => return Err(message.into()),
            }
        }
        if Instant::now() >= deadline {
            return Err("Home Lab probe timed out after 5 seconds".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}
