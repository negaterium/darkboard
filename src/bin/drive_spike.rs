#![cfg(windows)]

use darkboard_poc::system_telemetry::SystemTelemetryProvider;

fn main() -> Result<(), String> {
    let provider = SystemTelemetryProvider::new("C:\\");
    let drives = provider
        .enumerate_drives()
        .map_err(|error| format!("drive enumeration failed: {error:?}"))?;
    println!("drive-spike: count={}", drives.len());
    for drive in drives {
        println!(
            "drive-spike: root={} kind={:?} label={:?} status={:?} used_percent={:?}",
            drive.root, drive.kind, drive.label, drive.disk.status, drive.disk.used_percent
        );
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("drive-spike is Windows-only");
}
