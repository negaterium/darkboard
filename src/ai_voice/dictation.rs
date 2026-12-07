//! A single explicit Record → Finish → transcription action.

use super::asr::{self, AsrError};
use super::capture::{Capture, CaptureControl, CaptureError};
use super::settings::VoiceSettings;
use super::transport::{Post, PostCancel, PostError};
use super::{CleartextConsent, VoiceOrigin};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

pub const WHISPER_REQUIRED: &str =
    "Approve and save a Whisper address in Preferences › Voice services.";

type Outcome = Result<String, &'static str>;

/// The UI retains this ticket until the reaper reports that the owner has joined.
/// On shutdown, dropping an outstanding ticket cancels and joins independently
/// of event-loop delivery. Drop it outside UI dispatch in that case.
pub struct Dictation {
    endpoint: (VoiceOrigin, CleartextConsent),
    cancellation: DictationCancel,
    reaper: Option<JoinHandle<()>>,
}

/// A stop signal that never joins the owner or touches UI state.
#[derive(Clone)]
pub struct DictationCancel {
    control: CaptureControl,
    command: Arc<Mutex<Command>>,
}

enum Command {
    Record,
    Finish {
        post: Option<Post>,
        cancel: PostCancel,
    },
    Cancel,
}

impl Dictation {
    /// Validate consent before creating controls or starting an action owner.
    /// Both notifications run off the UI thread. `reaped` runs only after join.
    pub fn start(
        settings: VoiceSettings,
        recording: impl FnOnce() + Send + 'static,
        reaped: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let endpoint = settings.asr_endpoint().ok_or(WHISPER_REQUIRED)?;
        let (capture, control) = Capture::new().map_err(capture_message)?;
        Self::spawn(
            endpoint,
            control,
            move || capture.run(recording),
            move |pcm, post| asr::transcribe(&settings, &pcm, post),
            reaped,
        )
    }

    fn spawn(
        endpoint: (VoiceOrigin, CleartextConsent),
        control: CaptureControl,
        capture: impl FnOnce() -> Result<Vec<u8>, CaptureError> + Send + 'static,
        transcribe: impl FnOnce(Vec<u8>, Post) -> Result<String, AsrError> + Send + 'static,
        reaped: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let command = Arc::new(Mutex::new(Command::Record));
        let worker_command = Arc::clone(&command);
        let worker_control = control.clone();
        let reaper = thread::Builder::new()
            .name("voice-reaper".into())
            .spawn(move || {
                // Start the owner from the reaper so every successfully
                // started owner has a joiner even if the UI has already quit.
                let result = thread::Builder::new()
                    .name("dictation".into())
                    .spawn(move || run(&worker_command, &worker_control, capture, transcribe))
                    .map_err(|_| "Could not start the dictation worker.")
                    .and_then(|owner| {
                        owner
                            .join()
                            .unwrap_or(Err("Dictation stopped unexpectedly."))
                    });
                reaped(result);
            })
            .map_err(|_| "Could not start the dictation reaper.")?;
        Ok(Self {
            endpoint,
            cancellation: DictationCancel { control, command },
            reaper: Some(reaper),
        })
    }

    pub fn matches_settings(&self, settings: &VoiceSettings) -> bool {
        settings.asr_endpoint() == Some(self.endpoint)
    }

    /// Latch exactly one POST and its deadline before waking capture.
    pub fn finish(&self, finished_at: Instant) -> Result<(), &'static str> {
        let mut command = self
            .cancellation
            .command
            .lock()
            .expect("dictation command lock");
        if matches!(*command, Command::Record) {
            let (post, cancel) = asr::action_at(finished_at);
            *command = Command::Finish {
                post: Some(post),
                cancel,
            };
            if let Err(error) = self.cancellation.control.finish() {
                *command = Command::Cancel;
                let _ = self.cancellation.control.cancel();
                return Err(capture_message(error));
            }
        }
        Ok(())
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn cancel_handle(&self) -> DictationCancel {
        self.cancellation.clone()
    }

    /// Call only upon the joined-owner notification for this ticket.
    pub fn acknowledge(mut self) {
        // The reaper has joined the action owner and is only returning from
        // its notification. UI dispatch must never join a background thread.
        drop(self.reaper.take());
    }
}

impl DictationCancel {
    pub fn cancel(&self) {
        let mut command = self.command.lock().expect("dictation command lock");
        if let Command::Finish { cancel, .. } = &*command {
            cancel.cancel();
        }
        *command = Command::Cancel;
        // The worker still owns the handles. A failed control signal cannot
        // publish a result or release the ticket ahead of the actual join.
        let _ = self.control.cancel();
    }
}

impl Drop for Dictation {
    fn drop(&mut self) {
        if let Some(reaper) = self.reaper.take() {
            self.cancel();
            let _ = reaper.join();
        }
    }
}

fn run(
    command: &Mutex<Command>,
    control: &CaptureControl,
    capture: impl FnOnce() -> Result<Vec<u8>, CaptureError>,
    transcribe: impl FnOnce(Vec<u8>, Post) -> Result<String, AsrError>,
) -> Outcome {
    let pcm = capture().map_err(capture_message)?;
    let post = match &mut *command.lock().expect("dictation command lock") {
        Command::Finish { post, .. } => post.take(),
        Command::Record | Command::Cancel => None,
    }
    .ok_or("Dictation cancelled.")?;
    if control.is_cancelled().map_err(capture_message)? {
        return Err("Dictation cancelled.");
    }
    post.check_active()
        .map_err(|error| asr_message(AsrError::Transport(error)))?;
    transcribe(pcm, post).map_err(asr_message)
}

fn capture_message(error: CaptureError) -> &'static str {
    match error {
        CaptureError::Cancelled => "Dictation cancelled.",
        CaptureError::Empty => {
            "No audio was captured. Record again and speak before pressing Finish."
        }
        CaptureError::Limit => {
            "The 60-second recording limit was reached. Record again and press Finish within 60 seconds."
        }
        CaptureError::OpenDeadline => "Opening the microphone timed out.",
        CaptureError::DeviceChanged => {
            "The microphone changed or disconnected. Record again to use the current microphone."
        }
        CaptureError::UnsupportedFormat => "The microphone format is unsupported.",
        _ => "Could not capture microphone audio. Check the Windows microphone settings.",
    }
}

fn asr_message(error: AsrError) -> &'static str {
    match error {
        AsrError::MissingWhisperSettings => WHISPER_REQUIRED,
        AsrError::EmptyTranscript => "Whisper returned an empty transcript.",
        AsrError::InvalidUtf8 => "Whisper returned invalid transcript text.",
        AsrError::Transport(PostError::Cancelled) => "Dictation cancelled.",
        AsrError::Transport(PostError::Deadline) => "Whisper transcription timed out.",
        AsrError::Transport(PostError::ResponseTooLarge) => {
            "Whisper returned a transcript that exceeds the size limit."
        }
        _ => "Could not transcribe the recording. Check the saved Whisper address and service.",
    }
}

#[cfg(test)]
mod tests;
