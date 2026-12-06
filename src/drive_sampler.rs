//! Worker-owned drive enumeration and capacity sampling.

use crate::{
    drive::DriveInfo,
    state::SnapshotStatus,
    system_telemetry::{DriveKind, DriveSnapshot, ReadingStatus, SystemTelemetryProvider},
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
};

enum Command {
    Poll,
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum DriveWorkerEvent {
    Snapshot(Vec<DriveInfo>),
    Error(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriveRequestError {
    Busy,
    Closed,
}

pub struct DriveWorker {
    command_tx: SyncSender<Command>,
    event_rx: Receiver<DriveWorkerEvent>,
    in_flight: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl DriveWorker {
    pub fn start() -> io::Result<Self> {
        let (command_tx, command_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::sync_channel(2);
        let in_flight = Arc::new(AtomicBool::new(false));
        let in_flight_for_thread = Arc::clone(&in_flight);
        let join = thread::Builder::new()
            .name("darkboard-drive-capacity".to_string())
            .spawn(move || {
                let provider = SystemTelemetryProvider::new("C:\\");
                while let Ok(command) = command_rx.recv() {
                    match command {
                        Command::Poll => {
                            let event = match provider.enumerate_drives() {
                                Ok(drives) => DriveWorkerEvent::Snapshot(
                                    drives.into_iter().map(to_drive_info).collect(),
                                ),
                                Err(error) => DriveWorkerEvent::Error(format!(
                                    "drive enumeration failed: {error:?}"
                                )),
                            };
                            let _ = event_tx.try_send(event);
                            in_flight_for_thread.store(false, Ordering::Release);
                        }
                        Command::Shutdown => break,
                    }
                }
                in_flight_for_thread.store(false, Ordering::Release);
            })?;
        Ok(Self {
            command_tx,
            event_rx,
            in_flight,
            join: Some(join),
        })
    }

    pub fn request_poll(&self) -> Result<(), DriveRequestError> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(DriveRequestError::Busy);
        }
        match self.command_tx.try_send(Command::Poll) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.in_flight.store(false, Ordering::Release);
                Err(DriveRequestError::Busy)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.in_flight.store(false, Ordering::Release);
                Err(DriveRequestError::Closed)
            }
        }
    }

    pub fn try_recv(&self) -> Option<DriveWorkerEvent> {
        self.event_rx.try_recv().ok()
    }
}

impl Drop for DriveWorker {
    fn drop(&mut self) {
        let _ = self.command_tx.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn to_drive_info(snapshot: DriveSnapshot) -> DriveInfo {
    let status = match snapshot.disk.status {
        ReadingStatus::Fresh => SnapshotStatus::Fresh,
        ReadingStatus::Priming | ReadingStatus::Reset => SnapshotStatus::Stale,
        ReadingStatus::Unavailable => SnapshotStatus::Unavailable,
        ReadingStatus::Malformed => SnapshotStatus::Malformed,
    };
    DriveInfo {
        root: snapshot.root.to_string(),
        kind: drive_kind_label(snapshot.kind).to_string(),
        label: snapshot.label.map(|label| label.to_string()),
        status,
        total_bytes: snapshot.disk.total_bytes,
        available_bytes: snapshot.disk.available_bytes,
        free_bytes: snapshot.disk.free_bytes,
        used_percent: snapshot.disk.used_percent,
    }
}

fn drive_kind_label(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Fixed => "Fixed",
        DriveKind::Removable => "Removable",
        DriveKind::Remote => "Remote",
        DriveKind::CdRom => "CD/DVD",
        DriveKind::RamDisk => "RAM disk",
        DriveKind::Unknown(_) => "Unknown",
    }
}
