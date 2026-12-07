//! One explicit microphone action. The caller runs it on its action worker and
//! retains a control handle on the initiating thread. Audio stays on the owner.

mod pcm;
mod wasapi;

use pcm::Pcm;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};

const MAX_RECORDING: Duration = Duration::from_secs(60);
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Eq, PartialEq)]
pub(super) enum CaptureError {
    Cancelled,
    Empty,
    Limit,
    OpenDeadline,
    DeviceChanged,
    UnsupportedFormat,
    DeviceBuffer,
    InvalidPacket,
    Discontinuity,
    Allocation,
    Wasapi { call: &'static str, code: i32 },
    Win32 { call: &'static str, code: u32 },
}

pub(super) struct Capture(CaptureControl);

/// Both commands latch for the lifetime of the action. Cancel takes precedence
/// through capture cleanup. The caller must also honor it before starting ASR.
#[derive(Clone)]
pub(super) struct CaptureControl(Arc<ControlEvents>);

struct ControlEvents {
    cancel: Event,
    finish: Event,
}

impl CaptureControl {
    pub(super) fn finish(&self) -> Result<(), CaptureError> {
        self.0.finish.signal()
    }

    pub(super) fn cancel(&self) -> Result<(), CaptureError> {
        self.0.cancel.signal()
    }

    pub(super) fn is_cancelled(&self) -> Result<bool, CaptureError> {
        self.0.cancel.is_set()
    }
}

impl Capture {
    /// Create only control events. `run` is the sole entry point that opens a mic.
    pub(super) fn new() -> Result<(Self, CaptureControl), CaptureError> {
        let control = CaptureControl(Arc::new(ControlEvents {
            cancel: Event::new(true)?,
            finish: Event::new(true)?,
        }));
        Ok((Self(control.clone()), control))
    }

    /// Run once on a dedicated action worker with no existing COM apartment.
    /// `recording` runs on that worker after Start. PCM is returned after Stop,
    /// notification unregistration, and native resource release.
    pub(super) fn run(self, recording: impl FnOnce()) -> Result<Vec<u8>, CaptureError> {
        let invalidated = Arc::new(Event::new(true)?);
        let signals = Signals {
            control: &self.0,
            invalidated: &invalidated,
        };
        let result = Self::record(&signals, recording);
        signals.check_interruption()?;
        result
    }

    fn record(signals: &Signals<'_>, recording: impl FnOnce()) -> Result<Vec<u8>, CaptureError> {
        let open_deadline = Instant::now() + OPEN_TIMEOUT;
        let check_open = || signals.check_open(open_deadline);
        check_open()?;
        let _apartment = wasapi::Apartment::init()?;
        check_open()?;
        let mut stream = wasapi::Stream::open(signals.invalidated, check_open)?;
        check_open()?;
        let mut pcm = Pcm::new(stream.format())?;
        stream.verify_endpoint()?;
        check_open()?;

        // Count conservatively from entry to Start, which is synchronous.
        let started = Instant::now();
        stream.start()?;
        if Instant::now() >= open_deadline {
            return Err(CaptureError::OpenDeadline);
        }
        let deadline = started + MAX_RECORDING;
        if !signals.finish_requested(deadline)? {
            recording();
            collect_packets(signals, stream.ready(), deadline, &mut pcm, |pcm| {
                stream.read_packet(pcm)
            })?;
        }

        stream.stop()?;
        stream.verify_endpoint()?;
        stream.close()?;
        pcm.finish()
    }
}

fn collect_packets(
    signals: &Signals<'_>,
    ready: &Event,
    deadline: Instant,
    pcm: &mut Pcm,
    mut read_packet: impl FnMut(&mut Pcm) -> Result<bool, CaptureError>,
) -> Result<(), CaptureError> {
    loop {
        signals.wait(ready, deadline)?;
        loop {
            if signals.finish_requested(deadline)? {
                return Ok(());
            }
            // Read and release at most one bounded packet between checks.
            if !read_packet(pcm)? {
                break;
            }
        }
    }
}

struct Signals<'a> {
    control: &'a CaptureControl,
    invalidated: &'a Arc<Event>,
}

impl Signals<'_> {
    fn handles(&self) -> [HANDLE; 3] {
        [
            self.control.0.cancel.raw(),
            self.invalidated.raw(),
            self.control.0.finish.raw(),
        ]
    }

    fn check_interruption(&self) -> Result<(), CaptureError> {
        match wait(&self.handles()[..2], 0)? {
            Some(0) => Err(CaptureError::Cancelled),
            Some(_) => Err(CaptureError::DeviceChanged),
            None => Ok(()),
        }
    }

    fn check_open(&self, deadline: Instant) -> Result<(), CaptureError> {
        match self.finish_requested(deadline) {
            Err(CaptureError::Limit) => Err(CaptureError::OpenDeadline),
            Ok(true) => Err(CaptureError::Empty),
            outcome => outcome.map(|_| ()),
        }
    }

    fn finish_requested(&self, deadline: Instant) -> Result<bool, CaptureError> {
        let signal = wait(&self.handles(), 0)?;
        match signal {
            Some(0) => Err(CaptureError::Cancelled),
            Some(1) => Err(CaptureError::DeviceChanged),
            _ if Instant::now() >= deadline => Err(CaptureError::Limit),
            _ => Ok(signal.is_some()),
        }
    }

    fn wait(&self, ready: &Event, deadline: Instant) -> Result<(), CaptureError> {
        let [cancel, invalidated, finish] = self.handles();
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.as_nanos().div_ceil(1_000_000) as u32;
        wait(&[cancel, invalidated, finish, ready.raw()], timeout_ms)?;
        Ok(())
    }
}

struct Event(OwnedHandle);

impl Event {
    fn new(manual_reset: bool) -> Result<Self, CaptureError> {
        let handle = unsafe { CreateEventW(null(), i32::from(manual_reset), 0, null()) };
        if handle.is_null() {
            return Err(win32_error("CreateEventW"));
        }
        // SAFETY: CreateEventW returned a new owned handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }

    fn signal(&self) -> Result<(), CaptureError> {
        if unsafe { SetEvent(self.raw()) } == 0 {
            return Err(win32_error("SetEvent"));
        }
        Ok(())
    }

    fn is_set(&self) -> Result<bool, CaptureError> {
        Ok(wait(&[self.raw()], 0)?.is_some())
    }
}

fn wait(handles: &[HANDLE], timeout_ms: u32) -> Result<Option<usize>, CaptureError> {
    // The calling owner retains every event for the entire wait.
    let result =
        unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout_ms) };
    match result {
        WAIT_TIMEOUT => Ok(None),
        index if (WAIT_OBJECT_0..WAIT_OBJECT_0 + handles.len() as u32).contains(&index) => {
            Ok(Some((index - WAIT_OBJECT_0) as usize))
        }
        _ => Err(win32_error("WaitForMultipleObjects")),
    }
}

fn win32_error(call: &'static str) -> CaptureError {
    CaptureError::Win32 {
        call,
        code: unsafe { GetLastError() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_is_latched_and_a_later_cancel_wins() {
        let (_, control) = Capture::new().unwrap();
        let invalidated = Arc::new(Event::new(true).unwrap());
        let signals = Signals {
            control: &control,
            invalidated: &invalidated,
        };
        let deadline = Instant::now() + MAX_RECORDING;
        assert_eq!(signals.finish_requested(deadline), Ok(false));
        control.finish().unwrap();
        assert_eq!(signals.finish_requested(deadline), Ok(true));
        assert_eq!(signals.finish_requested(deadline), Ok(true));
        assert_eq!(
            signals.finish_requested(Instant::now()),
            Err(CaptureError::Limit)
        );
        invalidated.signal().unwrap();
        assert_eq!(
            signals.finish_requested(deadline),
            Err(CaptureError::DeviceChanged)
        );
        control.cancel().unwrap();
        assert!(control.is_cancelled().unwrap());
        assert_eq!(signals.check_interruption(), Err(CaptureError::Cancelled));
        assert_eq!(
            signals.finish_requested(deadline),
            Err(CaptureError::Cancelled)
        );
    }

    #[test]
    fn setup_checks_latched_commands_and_deadline() {
        let (_, control) = Capture::new().unwrap();
        let invalidated = Arc::new(Event::new(true).unwrap());
        let signals = Signals {
            control: &control,
            invalidated: &invalidated,
        };
        let deadline = Instant::now() + OPEN_TIMEOUT;
        assert_eq!(
            signals.check_open(Instant::now()),
            Err(CaptureError::OpenDeadline)
        );
        control.finish().unwrap();
        assert_eq!(signals.check_open(deadline), Err(CaptureError::Empty));
        control.cancel().unwrap();
        assert_eq!(signals.check_open(deadline), Err(CaptureError::Cancelled));
    }

    #[test]
    fn fake_packets_only_return_pcm_after_uninterrupted_finish() {
        for error in [
            None,
            Some(CaptureError::Cancelled),
            Some(CaptureError::DeviceChanged),
        ] {
            let (_, control) = Capture::new().unwrap();
            let invalidated = Arc::new(Event::new(true).unwrap());
            let signals = Signals {
                control: &control,
                invalidated: &invalidated,
            };
            let ready = Event::new(false).unwrap();
            ready.signal().unwrap();
            let deadline = Instant::now() + MAX_RECORDING;
            let mut pcm = Pcm::new(pcm::test_format()).unwrap();
            let mut packets = 0;
            let result = collect_packets(&signals, &ready, deadline, &mut pcm, |pcm| {
                packets += 1;
                assert_eq!(packets, 1);
                pcm.push(12, None, false)?;
                control.finish()?;
                match error {
                    Some(CaptureError::Cancelled) => control.cancel()?,
                    Some(CaptureError::DeviceChanged) => invalidated.signal()?,
                    _ => {}
                }
                Ok(true)
            })
            .and_then(|()| pcm.finish());
            assert_eq!(result, error.map_or_else(|| Ok(vec![0; 8]), Err));
            assert_eq!(packets, 1);
        }
    }
}
