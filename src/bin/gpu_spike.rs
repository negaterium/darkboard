#![cfg(windows)]

use std::{thread, time::Duration};

use darkboard_poc::system_telemetry::{
    SystemTelemetryWorker, TelemetryWorkerEvent, WorkerCommandError,
};

fn main() -> Result<(), String> {
    let worker = SystemTelemetryWorker::start("C:\\", 100, 500)
        .map_err(|error| format!("GPU worker failed: {error}"))?;
    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(750));
    print_gpu("first", drain(&worker));

    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(750));
    print_gpu("second", drain(&worker));

    worker.request_poll(true).map_err(format_command_error)?;
    thread::sleep(Duration::from_millis(750));
    print_gpu("third", drain(&worker));
    Ok(())
}

fn drain(worker: &SystemTelemetryWorker) -> Vec<TelemetryWorkerEvent> {
    let mut events = Vec::new();
    while let Some(event) = worker.try_recv() {
        events.push(event);
    }
    events
}

fn format_command_error(error: WorkerCommandError) -> String {
    format!("GPU worker command failed: {error:?}")
}

fn print_gpu(label: &str, events: Vec<TelemetryWorkerEvent>) {
    for event in events {
        match event {
            TelemetryWorkerEvent::Snapshot { snapshot, .. } => {
                println!(
                    "gpu-spike: {label} generation={} status={:?} percent={:?} error={:?} adapters={:?}",
                    snapshot.generation,
                    snapshot.gpu.status,
                    snapshot.gpu.percent,
                    snapshot.gpu.error,
                    snapshot.gpu_adapters.status,
                );
                for adapter in snapshot.gpu_adapters.adapters.iter() {
                    println!(
                        "gpu-spike: {label} adapter luid=0x{:016X} vendor=0x{:04X} device=0x{:04X} name={:?} software={} remote={} dedicated={}MiB local={:?}/{:?}MiB non_local={:?}/{:?}MiB",
                        adapter.id.luid,
                        adapter.id.vendor_id,
                        adapter.id.device_id,
                        adapter.name,
                        adapter.is_software,
                        adapter.is_remote,
                        adapter.dedicated_video_memory_bytes / (1024 * 1024),
                        adapter
                            .local_memory
                            .current_usage_bytes
                            .map(|bytes| bytes / (1024 * 1024)),
                        adapter
                            .local_memory
                            .budget_bytes
                            .map(|bytes| bytes / (1024 * 1024)),
                        adapter
                            .non_local_memory
                            .current_usage_bytes
                            .map(|bytes| bytes / (1024 * 1024)),
                        adapter
                            .non_local_memory
                            .budget_bytes
                            .map(|bytes| bytes / (1024 * 1024)),
                    );
                }
            }
            other => println!("gpu-spike: {label} event={other:?}"),
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("gpu-spike is Windows-only");
}
