//! One explicit Kokoro synthesis and speaker action.

mod pcm;
mod wasapi;

use super::settings::VoiceSettings;
use super::transport::{Post, PostCancel, PostError};
use super::tts::{self, SpeechClip, TtsError};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};

pub const KOKORO_REQUIRED: &str = "Approve and save a Kokoro address and voice, and enable read-aloud in Preferences › Voice services.";
pub const TEXT_TOO_LONG: &str = "Read aloud supports replies of up to 1,000 characters and 4 KiB.";
pub const MAX_TEXT_BYTES: usize = tts::MAX_INPUT_BYTES;
const CANCELLED: &str = "Reading stopped.";

type Outcome = Result<(), &'static str>;

pub struct Playback {
    cancellation: PlaybackCancel,
    reaper: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct PlaybackCancel {
    render: Arc<Event>,
    post: PostCancel,
}

impl PlaybackCancel {
    pub fn cancel(&self) {
        self.render.signal();
        self.post.cancel();
    }
}

impl Playback {
    pub fn validate_text(input: &str) -> Outcome {
        tts::validate_input(input).map_err(synthesis_message)
    }

    /// Validate the saved snapshot on the worker before synthesis and again
    /// before rendering. An external edit can race the POST after the check.
    /// Neither an external edit nor cancellation can recall bytes already sent.
    pub fn start(
        settings: VoiceSettings,
        input: String,
        clicked_at: Instant,
        arm_cancel: impl FnOnce(PlaybackCancel),
        check_settings: impl Fn() -> Outcome + Send + 'static,
        reading: impl FnOnce() + Send + 'static,
        reaped: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Self, &'static str> {
        if settings.kokoro_endpoint().is_none() {
            return Err(KOKORO_REQUIRED);
        }
        Self::validate_text(&input)?;
        Self::spawn(
            clicked_at,
            arm_cancel,
            move |post| tts::synthesize(&settings, &input, post),
            check_settings,
            move |clip, cancel| wasapi::play(clip, cancel, reading),
            reaped,
        )
    }

    fn spawn(
        clicked_at: Instant,
        arm_cancel: impl FnOnce(PlaybackCancel),
        synthesize: impl FnOnce(Post) -> Result<SpeechClip, TtsError> + Send + 'static,
        check_settings: impl Fn() -> Outcome + Send + 'static,
        render: impl FnOnce(&SpeechClip, &Event) -> Result<(), RenderError> + Send + 'static,
        reaped: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let render_cancel = Arc::new(Event::new(true).map_err(RenderError::message)?);
        let (post, post_cancel) = tts::action_at(clicked_at);
        let worker_cancel = Arc::clone(&render_cancel);
        let cancellation = PlaybackCancel {
            render: render_cancel,
            post: post_cancel,
        };
        // The visibility hook can cancel before the owner can issue a POST.
        arm_cancel(cancellation.clone());
        let reaper = thread::Builder::new()
            .name("voice-reaper".into())
            .spawn(move || {
                // Every owner starts inside its joiner, independent of UI delivery.
                let result = thread::Builder::new()
                    .name("kokoro-playback".into())
                    .spawn(move || {
                        let check_post = || {
                            post.check_active()
                                .map_err(|error| synthesis_message(TtsError::Transport(error)))
                        };
                        check_post()?;
                        check_settings()?;
                        check_post()?;
                        let clip = synthesize(post).map_err(synthesis_message)?;
                        worker_cancel.check().map_err(RenderError::message)?;
                        check_settings()?;
                        render(&clip, &worker_cancel).map_err(RenderError::message)
                    })
                    .map_err(|_| "Could not start the playback worker.")
                    .and_then(|owner| {
                        owner
                            .join()
                            .unwrap_or(Err("Playback stopped unexpectedly."))
                    });
                reaped(result);
            })
            .map_err(|_| "Could not start the playback reaper.")?;
        Ok(Self {
            cancellation,
            reaper: Some(reaper),
        })
    }

    #[cfg(test)]
    fn cancel_handle(&self) -> PlaybackCancel {
        self.cancellation.clone()
    }

    /// Call only after the joined-owner notification for this ticket.
    pub fn acknowledge(mut self) {
        drop(self.reaper.take());
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        if let Some(reaper) = self.reaper.take() {
            self.cancellation.cancel();
            let _ = reaper.join();
        }
    }
}

fn synthesis_message(error: TtsError) -> &'static str {
    match error {
        TtsError::ReadAloudUnavailable => KOKORO_REQUIRED,
        TtsError::EmptyInput => "This reply has no text to read.",
        TtsError::InputTooLong => TEXT_TOO_LONG,
        TtsError::Wav(_) => "Kokoro returned unsupported or invalid WAV audio.",
        TtsError::Transport(PostError::Cancelled) => CANCELLED,
        TtsError::Transport(PostError::Deadline) => "Kokoro synthesis timed out.",
        TtsError::Transport(PostError::ResponseTooLarge) => "Kokoro audio exceeds the size limit.",
        _ => "Could not prepare speech. Check the saved Kokoro address, voice, and service.",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderError {
    Cancelled,
    DeviceChanged,
    Deadline,
    UnsupportedFormat,
    Native,
}

impl RenderError {
    fn message(self) -> &'static str {
        match self {
            Self::Cancelled => CANCELLED,
            Self::DeviceChanged => "The speakers changed or disconnected. Select Read aloud again.",
            Self::Deadline => "Speaker setup or playback timed out.",
            Self::UnsupportedFormat => "The Windows speaker format or buffer size is unsupported.",
            Self::Native => "Could not play audio. Check the Windows audio output settings.",
        }
    }
}

struct Event(OwnedHandle);

impl Event {
    fn new(manual_reset: bool) -> Result<Self, RenderError> {
        let raw = unsafe { CreateEventW(null(), i32::from(manual_reset), 0, null()) };
        if raw.is_null() {
            return Err(RenderError::Native);
        }
        // SAFETY: CreateEventW returned a new owned handle.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }

    fn signal(&self) {
        // The owned handle stays valid for the duration of this call.
        unsafe { SetEvent(self.raw()) };
    }

    fn check(&self) -> Result<(), RenderError> {
        match wait(&[self.raw()], Duration::ZERO)? {
            Some(_) => Err(RenderError::Cancelled),
            None => Ok(()),
        }
    }
}

fn wait(handles: &[HANDLE], timeout: Duration) -> Result<Option<usize>, RenderError> {
    let ms = timeout.as_nanos().div_ceil(1_000_000) as u32;
    // The calling owner retains every event for the entire wait.
    let result = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms) };
    match result {
        WAIT_TIMEOUT => Ok(None),
        index if (WAIT_OBJECT_0..WAIT_OBJECT_0 + handles.len() as u32).contains(&index) => {
            Ok(Some((index - WAIT_OBJECT_0) as usize))
        }
        _ => Err(RenderError::Native),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::mpsc::sync_channel;

    pub(super) const WATCHDOG: Duration = Duration::from_secs(5);

    pub(super) fn clip(samples: &[i16]) -> SpeechClip {
        let bytes = (samples.len() * 2) as u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(24_000_u32.to_le_bytes());
        wav.extend(48_000_u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend(bytes.to_le_bytes());
        wav.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        SpeechClip::from_wav(wav).unwrap()
    }

    #[test]
    fn stop_during_synthesis_prevents_render_even_if_synthesis_returns_a_clip() {
        let (entered_tx, entered_rx) = sync_channel(0);
        let (resume_tx, resume_rx) = sync_channel(0);
        let (done_tx, done_rx) = sync_channel(1);
        let playback = Playback::spawn(
            Instant::now(),
            |_| {},
            move |post| {
                entered_tx.send(()).unwrap();
                resume_rx.recv_timeout(WATCHDOG).unwrap();
                assert_eq!(post.check_active(), Err(PostError::Cancelled));
                Ok(clip(&[1, 2]))
            },
            {
                let first_check = Cell::new(true);
                move || {
                    assert!(
                        first_check.replace(false),
                        "cancelled synthesis reached the render gate"
                    );
                    Ok(())
                }
            },
            |_, _| panic!("cancelled synthesis must not play"),
            move |result| done_tx.send(result).unwrap(),
        )
        .unwrap();
        entered_rx.recv_timeout(WATCHDOG).unwrap();
        playback.cancel_handle().cancel();
        resume_tx.send(()).unwrap();
        assert_eq!(done_rx.recv_timeout(WATCHDOG).unwrap(), Err(CANCELLED));
        playback.acknowledge();
    }

    #[test]
    fn stop_wakes_render_and_worker_drops_before_acknowledgement() {
        struct RenderOwner(std::sync::mpsc::SyncSender<()>);
        impl Drop for RenderOwner {
            fn drop(&mut self) {
                self.0.send(()).unwrap();
            }
        }
        let (entered_tx, entered_rx) = sync_channel(0);
        let (dropped_tx, dropped_rx) = sync_channel(1);
        let (done_tx, done_rx) = sync_channel(1);
        let playback = Playback::spawn(
            Instant::now(),
            |_| {},
            |_| Ok(clip(&[-32768, 32767])),
            || Ok(()),
            move |clip, cancel| {
                let _render = RenderOwner(dropped_tx);
                assert_eq!(clip.pcm(), &[0, 128, 255, 127]);
                entered_tx.send(()).unwrap();
                assert_eq!(wait(&[cancel.raw()], WATCHDOG), Ok(Some(0)));
                cancel.check()
            },
            move |result| done_tx.send(result).unwrap(),
        )
        .unwrap();
        entered_rx.recv_timeout(WATCHDOG).unwrap();
        playback.cancel_handle().cancel();
        assert_eq!(done_rx.recv_timeout(WATCHDOG).unwrap(), Err(CANCELLED));
        dropped_rx.try_recv().unwrap();
        playback.acknowledge();
    }

    #[test]
    fn invalid_audio_and_changed_settings_do_not_open_render() {
        for (invalid_wav, expected) in [
            (true, "Kokoro returned unsupported or invalid WAV audio."),
            (false, "Settings changed."),
        ] {
            let (done_tx, done_rx) = sync_channel(1);
            let first_check = Cell::new(true);
            let playback = Playback::spawn(
                Instant::now(),
                |_| {},
                move |_| {
                    if invalid_wav {
                        SpeechClip::from_wav(b"RIFF".to_vec())
                    } else {
                        Ok(clip(&[1]))
                    }
                },
                move || {
                    if first_check.replace(false) {
                        Ok(())
                    } else {
                        Err("Settings changed.")
                    }
                },
                |_, _| panic!("invalid or stale response must not play"),
                move |result| done_tx.send(result).unwrap(),
            )
            .unwrap();
            assert_eq!(done_rx.recv_timeout(WATCHDOG).unwrap(), Err(expected));
            playback.acknowledge();
        }
    }

    #[test]
    fn changed_settings_or_stop_at_pre_post_gate_prevents_synthesis() {
        for stop in [false, true] {
            let (entered_tx, entered_rx) = sync_channel(0);
            let (resume_tx, resume_rx) = sync_channel(0);
            let (done_tx, done_rx) = sync_channel(1);
            let playback = Playback::spawn(
                Instant::now(),
                |_| {},
                |_| panic!("synthesis would POST after the pre-POST gate failed"),
                move || {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv_timeout(WATCHDOG).unwrap()
                },
                |_, _| panic!("the pre-POST gate must also prevent rendering"),
                move |result| done_tx.send(result).unwrap(),
            )
            .unwrap();
            entered_rx.recv_timeout(WATCHDOG).unwrap();
            let expected = if stop {
                playback.cancel_handle().cancel();
                resume_tx.send(Ok(())).unwrap();
                CANCELLED
            } else {
                resume_tx.send(Err("Settings changed.")).unwrap();
                "Settings changed."
            };
            assert_eq!(done_rx.recv_timeout(WATCHDOG).unwrap(), Err(expected));
            playback.acknowledge();
        }
    }

    #[test]
    fn cancellation_armed_before_launch_prevents_synthesis() {
        let (done_tx, done_rx) = sync_channel(1);
        let playback = Playback::spawn(
            Instant::now(),
            |cancel| cancel.cancel(),
            |_| panic!("cancelled before launch"),
            || panic!("cancelled before launch"),
            |_, _| panic!("cancelled before launch"),
            move |result| done_tx.send(result).unwrap(),
        )
        .unwrap();
        assert_eq!(done_rx.recv_timeout(WATCHDOG).unwrap(), Err(CANCELLED));
        playback.acknowledge();
    }
}
