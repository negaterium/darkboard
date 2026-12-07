use super::*;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

const WATCHDOG: Duration = Duration::from_secs(5);

fn receive<T>(receiver: &Receiver<T>) -> T {
    receiver
        .recv_timeout(WATCHDOG)
        .expect("dictation test watchdog")
}

fn configured() -> VoiceSettings {
    VoiceSettings::default()
        .with_whisper("http://127.0.0.1:9100", true)
        .unwrap()
}

fn start_fake(
    capture: impl FnOnce() -> Result<Vec<u8>, CaptureError> + Send + 'static,
    transcribe: impl FnOnce(Vec<u8>, Post) -> Result<String, AsrError> + Send + 'static,
) -> (Dictation, Receiver<Outcome>) {
    // Control events are real. No capture stream or HTTP session is opened.
    let (_, control) = Capture::new().unwrap();
    let (reaped, result) = mpsc::channel();
    let action = Dictation::spawn(
        configured().asr_endpoint().unwrap(),
        control,
        capture,
        transcribe,
        move |outcome| reaped.send(outcome).unwrap(),
    )
    .unwrap();
    (action, result)
}

#[test]
fn record_without_approved_settings_starts_no_action() {
    let result = Dictation::start(
        VoiceSettings::default(),
        || panic!("capture started"),
        |_| panic!("reaper started"),
    );
    assert!(matches!(result, Err(WHISPER_REQUIRED)));
}

#[test]
fn finish_latches_one_post_and_reaps_after_owner_returns() {
    let (recording, started) = mpsc::channel();
    let (end_capture, capture_done) = mpsc::channel();
    let (upload, uploading) = mpsc::channel();
    let (end_upload, upload_done) = mpsc::channel();
    let (action, result) = start_fake(
        move || {
            recording.send(()).unwrap();
            receive(&capture_done);
            Ok(vec![1, 2])
        },
        move |pcm, post| {
            assert_eq!(pcm, [1, 2]);
            assert_eq!(post.check_active(), Ok(()));
            upload.send(()).unwrap();
            receive(&upload_done);
            Ok("transcript".into())
        },
    );
    receive(&started);
    assert_eq!(uploading.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(action.matches_settings(&configured()));
    assert!(!action.matches_settings(&VoiceSettings::default()));
    action.finish(Instant::now()).unwrap();
    // This would expire the POST if a second Finish replaced its deadline.
    action
        .finish(Instant::now() - Duration::from_secs(31))
        .unwrap();
    end_capture.send(()).unwrap();
    receive(&uploading);
    assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
    end_upload.send(()).unwrap();
    assert_eq!(receive(&result), Ok("transcript".into()));
    action.acknowledge();
}

#[test]
fn cancel_on_either_side_of_finish_prevents_capture_handoff() {
    for finish in [false, true] {
        let (end_capture, capture_done) = mpsc::channel();
        let (action, result) = start_fake(
            move || {
                receive(&capture_done);
                Ok(vec![0; 2])
            },
            |_, _| panic!("cancelled capture was uploaded"),
        );
        if finish {
            action.finish(Instant::now()).unwrap();
        }
        action.cancel();
        action.finish(Instant::now()).unwrap();
        assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
        end_capture.send(()).unwrap();
        assert_eq!(receive(&result), Err("Dictation cancelled."));
        action.acknowledge();
    }
}

#[test]
fn cancel_during_asr_signals_post_and_waits_for_drain() {
    let (end_capture, capture_done) = mpsc::channel();
    let (upload, uploading) = mpsc::channel();
    let (drain, drained) = mpsc::channel();
    let (action, result) = start_fake(
        move || {
            receive(&capture_done);
            Ok(vec![0; 2])
        },
        move |_, post| {
            upload.send(()).unwrap();
            receive(&drained);
            post.check_active()?;
            panic!("cancelled POST was still active");
        },
    );
    let cancel_from_window = action.cancel_handle();
    action.finish(Instant::now()).unwrap();
    end_capture.send(()).unwrap();
    receive(&uploading);
    cancel_from_window.cancel();
    assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Empty));
    drain.send(()).unwrap();
    assert_eq!(receive(&result), Err("Dictation cancelled."));
    action.acknowledge();
}

#[test]
fn finish_deadline_covers_capture_cleanup_and_cap_never_uploads() {
    for (capture_result, outcome) in [
        (Ok(vec![0; 2]), "Whisper transcription timed out."),
        (
            Err(CaptureError::Limit),
            capture_message(CaptureError::Limit),
        ),
    ] {
        let (end_capture, capture_done) = mpsc::channel();
        let (action, result) = start_fake(
            move || {
                receive(&capture_done);
                capture_result
            },
            |_, _| panic!("expired audio was uploaded"),
        );
        action
            .finish(Instant::now() - Duration::from_secs(31))
            .unwrap();
        end_capture.send(()).unwrap();
        assert_eq!(receive(&result), Err(outcome));
        action.acknowledge();
    }
}

#[test]
fn shutdown_joins_without_delivery_and_reaper_handles_owner_panic() {
    let (action, result) = start_fake(
        || panic!("simulated capture panic"),
        |_, _| panic!("failed capture was uploaded"),
    );
    drop(action);
    assert_eq!(receive(&result), Err("Dictation stopped unexpectedly."));
    assert_eq!(result.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}
