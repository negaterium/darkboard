use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use darkboard_poc::ai_chat::MAX_MESSAGE_BYTES;
use darkboard_poc::ai_voice_dictation::{Dictation, WHISPER_REQUIRED};
use darkboard_poc::ai_voice_playback::{KOKORO_REQUIRED, MAX_TEXT_BYTES, Playback, TEXT_TOO_LONG};
use darkboard_poc::ai_voice_settings::VoiceSettings;
use darkboard_poc::native_window::VisibilityWatch;
use slint::{ComponentHandle, Model, SharedString};

use crate::{AppWindow, DictationPhase, TranscriptAction, VoiceDictation};

const WHISPER_CHANGED: &str = "Saved Whisper settings changed. Record again.";
const KOKORO_CHANGED: &str = "Saved Kokoro settings changed. Select Read aloud again.";
type Stop = Box<dyn Fn()>;
type Visible = Box<dyn Fn() -> bool>;

trait Action {
    fn finish(&self, _finished_at: Instant) -> Result<(), &'static str> {
        Err("No recording to finish.")
    }

    fn acknowledge(self: Box<Self>);
}

impl Action for Playback {
    fn acknowledge(self: Box<Self>) {
        Playback::acknowledge(*self);
    }
}

impl Action for Dictation {
    fn finish(&self, finished_at: Instant) -> Result<(), &'static str> {
        Dictation::finish(self, finished_at)
    }

    fn acknowledge(self: Box<Self>) {
        Dictation::acknowledge(*self);
    }
}

struct Ticket {
    id: i32,
    settings: SettingsStamp,
    visible: Visible,
    stop: Rc<RefCell<Option<Stop>>>,
    pending: Option<Box<dyn Action>>,
    discard_status: Option<&'static str>,
}

enum SettingsStamp {
    Whisper(String),
    Kokoro(KokoroSettings),
}

#[derive(Clone, PartialEq, Eq)]
struct KokoroSettings {
    origin: String,
    voice: String,
}

impl KokoroSettings {
    fn from_saved(settings: &VoiceSettings) -> Option<Self> {
        settings.read_aloud().then(|| Self {
            origin: settings.kokoro_origin().unwrap_or_default(),
            voice: settings.kokoro_voice_id().to_owned(),
        })
    }

    fn check(&self, path: &Path) -> Result<(), &'static str> {
        let current = VoiceSettings::load_from(path)
            .map_err(|_| "Could not reload voice preferences. Check the saved Kokoro settings.")?;
        if Self::from_saved(&current).as_ref() == Some(self) {
            Ok(())
        } else {
            Err(KOKORO_CHANGED)
        }
    }
}

enum Request {
    Dictation,
    Read {
        text: String,
        clicked_at: Instant,
        path: PathBuf,
        stamp: KokoroSettings,
    },
}

type Observe = dyn Fn(&AppWindow, Box<dyn Fn()>) -> Option<Visible>;
type Start = dyn Fn(
    &AppWindow,
    i32,
    VoiceSettings,
    Request,
    &dyn Fn(Stop),
) -> Result<Box<dyn Action>, &'static str>;

#[derive(Default)]
struct State {
    next_id: i32,
    ticket: Option<Ticket>,
    confirming_draft: Option<SharedString>,
    context_revision: i32,
    shutting_down: bool,
}

pub(super) struct VoiceRuntime(Rc<RefCell<State>>);

impl VoiceRuntime {
    pub(super) fn shutdown(self, ui: &AppWindow) {
        ui.global::<VoiceDictation>().invoke_stop_accepting();
        let ticket = self.0.borrow_mut().ticket.take();
        drop(ticket); // The event loop is out of dispatch while the reaper joins.
    }
}

fn in_context(ui: &AppWindow) -> bool {
    ui.get_dashboard_visible() && ui.get_selected_tab() == "AI" && ui.get_ai_provider_local()
}

fn clear_confirmation(form: &VoiceDictation<'_>, state: &mut State) {
    state.confirming_draft = None;
    form.set_confirming(false);
}

fn invalidate(form: &VoiceDictation<'_>, state: &mut State, status: &'static str) {
    clear_confirmation(form, state);
    form.set_transcript("".into());
    if let Some(ticket) = state
        .ticket
        .as_mut()
        .filter(|ticket| ticket.pending.is_some())
    {
        signal_stop(&ticket.stop);
        ticket.discard_status.get_or_insert(status);
        form.set_phase(DictationPhase::Stopping);
        form.set_status(
            match ticket.settings {
                SettingsStamp::Whisper(..) => "Stopping dictation…",
                SettingsStamp::Kokoro(..) => "Stopping playback…",
            }
            .into(),
        );
    } else {
        state.ticket = None;
        form.set_phase(DictationPhase::Idle);
        form.set_status(status.into());
    }
}

fn signal_stop(slot: &RefCell<Option<Stop>>) {
    let stop = slot.borrow_mut().take();
    if let Some(stop) = stop {
        stop();
    }
}

impl Ticket {
    // App saves publish the effective saved origin directly. For external
    // edits we sample the bounded sidecar at Finish, successful completion,
    // and draft application. An edit between reads is not observed and
    // cannot revoke bytes already sent. No file watcher or timer is running.
    fn check_settings(&self, path: &Path) -> Result<(), &'static str> {
        match &self.settings {
            SettingsStamp::Whisper(origin) => {
                let settings = VoiceSettings::load_from(path).map_err(
                    |_| "Could not reload voice preferences. Check the saved Whisper settings.",
                )?;
                if settings.whisper_origin().as_ref() == Some(origin) {
                    Ok(())
                } else {
                    Err(WHISPER_CHANGED)
                }
            }
            SettingsStamp::Kokoro(settings) => settings.check(path),
        }
    }
}

pub(super) fn wire(ui: &AppWindow, path: PathBuf) -> VoiceRuntime {
    wire_with(
        ui,
        path,
        |ui, hidden| {
            let watch = VisibilityWatch::observe(ui.window(), hidden)?;
            Some(Box::new(move || watch.visible()))
        },
        start,
    )
}

fn start(
    ui: &AppWindow,
    id: i32,
    settings: VoiceSettings,
    request: Request,
    arm: &dyn Fn(Stop),
) -> Result<Box<dyn Action>, &'static str> {
    let phase_ui = ui.as_weak();
    let result_ui = ui.as_weak();
    if let Request::Read {
        text,
        clicked_at,
        path,
        stamp,
    } = request
    {
        let action = Playback::start(
            settings,
            text,
            clicked_at,
            |cancel| arm(Box::new(move || cancel.cancel())),
            move || stamp.check(&path),
            move || {
                let _ = phase_ui.upgrade_in_event_loop(move |ui| {
                    ui.global::<VoiceDictation>().invoke_reading(id);
                });
            },
            move |outcome| {
                let error = outcome.err().unwrap_or_default();
                let _ = result_ui.upgrade_in_event_loop(move |ui| {
                    ui.global::<VoiceDictation>()
                        .invoke_reaped(id, "".into(), error.into());
                });
            },
        )?;
        return Ok(Box::new(action));
    }
    let action = Dictation::start(
        settings,
        move || {
            let _ = phase_ui.upgrade_in_event_loop(move |ui| {
                ui.global::<VoiceDictation>().invoke_recording(id);
            });
        },
        move |outcome| {
            let (transcript, error) = match outcome {
                Ok(text) => (text, ""),
                Err(error) => (String::new(), error),
            };
            let _ = result_ui.upgrade_in_event_loop(move |ui| {
                ui.global::<VoiceDictation>()
                    .invoke_reaped(id, transcript.into(), error.into());
            });
        },
    )?;
    let cancel = action.cancel_handle();
    arm(Box::new(move || cancel.cancel()));
    Ok(Box::new(action))
}

fn start_ticket(
    ui: &AppWindow,
    state: &mut State,
    observe: &Observe,
    start: &Start,
    settings: VoiceSettings,
    request: Request,
) {
    let form = ui.global::<VoiceDictation>();
    let (stamp, phase, status) = match &request {
        Request::Dictation => {
            let Some(origin) = settings.whisper_origin() else {
                form.set_status(WHISPER_REQUIRED.into());
                return;
            };
            (
                SettingsStamp::Whisper(origin),
                DictationPhase::Opening,
                "Opening microphone…",
            )
        }
        Request::Read { stamp, .. } => (
            SettingsStamp::Kokoro(stamp.clone()),
            DictationPhase::Preparing,
            "Preparing speech with Kokoro…",
        ),
    };
    state.next_id = state.next_id.wrapping_add(1);
    let id = state.next_id;
    let stop = Rc::new(RefCell::new(None));
    let native_stop = Rc::clone(&stop);
    let native_ui = ui.as_weak();
    let Some(visible) = observe(
        ui,
        Box::new(move || {
            // Cancel synchronously even if restore races the queued update.
            signal_stop(&native_stop);
            let _ = native_ui.upgrade_in_event_loop(move |ui| {
                ui.global::<VoiceDictation>().invoke_native_hidden(id);
            });
        }),
    )
    .filter(|visible| visible()) else {
        form.set_status("Voice actions require a visible, monitored dashboard window.".into());
        return;
    };
    let arm = |stop_action| {
        *stop.borrow_mut() = Some(stop_action);
        if !visible() {
            signal_stop(&stop);
        }
    };
    match start(ui, id, settings, request, &arm) {
        Ok(action) => {
            let lost = !visible();
            state.ticket = Some(Ticket {
                id,
                settings: stamp,
                visible,
                stop,
                pending: Some(action),
                discard_status: None,
            });
            if lost {
                invalidate(&form, state, "");
            } else {
                form.set_phase(phase);
                form.set_status(status.into());
            }
        }
        Err(error) => form.set_status(error.into()),
    }
}

fn can_start(ui: &AppWindow, state: &State, form: &VoiceDictation<'_>) -> bool {
    in_context(ui)
        && !state.shutting_down
        && state.ticket.is_none()
        && form.get_phase() == DictationPhase::Idle
}

fn wire_with(
    ui: &AppWindow,
    path: PathBuf,
    observe: impl Fn(&AppWindow, Box<dyn Fn()>) -> Option<Visible> + 'static,
    start: impl Fn(
        &AppWindow,
        i32,
        VoiceSettings,
        Request,
        &dyn Fn(Stop),
    ) -> Result<Box<dyn Action>, &'static str>
    + 'static,
) -> VoiceRuntime {
    let form = ui.global::<VoiceDictation>();
    let state = Rc::new(RefCell::new(State::default()));
    form.set_available(true);
    form.set_read_aloud_available(
        VoiceSettings::load_from(&path).is_ok_and(|settings| settings.read_aloud()),
    );
    let observe: Rc<Observe> = Rc::new(observe);
    let start: Rc<Start> = Rc::new(start);

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    let record_path = path.clone();
    let record_observe = Rc::clone(&observe);
    let record_start = Rc::clone(&start);
    form.on_record(move || {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        let mut state = runtime.borrow_mut();
        if !can_start(&ui, &state, &form) {
            return;
        }
        let settings = match VoiceSettings::load_from(&record_path) {
            Ok(settings) => settings,
            Err(error) => {
                form.set_status(format!("Could not load voice preferences. {error}").into());
                return;
            }
        };
        start_ticket(
            &ui,
            &mut state,
            &*record_observe,
            &*record_start,
            settings,
            Request::Dictation,
        );
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    let read_path = path.clone();
    form.on_read_aloud(move |revision, row, displayed_body| {
        let clicked_at = Instant::now();
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        let mut state = runtime.borrow_mut();
        if !can_start(&ui, &state, &form)
            || ui.get_ai_config_open()
            || revision != state.context_revision
        {
            return;
        }
        let Some(message) = usize::try_from(row)
            .ok()
            .and_then(|row| ui.get_ai_messages().row_data(row))
            .filter(|message| !message.user && message.body == displayed_body)
        else {
            return;
        };
        let settings = match VoiceSettings::load_from(&read_path) {
            Ok(settings) => settings,
            Err(error) => {
                form.set_status(format!("Could not load voice preferences. {error}").into());
                form.set_read_aloud_available(false);
                return;
            }
        };
        let stamp = KokoroSettings::from_saved(&settings);
        form.set_read_aloud_available(stamp.is_some());
        let Some(stamp) = stamp else {
            form.set_status(KOKORO_REQUIRED.into());
            return;
        };
        let text = match speech_text(&message) {
            Ok(text) => text,
            Err(status) => {
                form.set_status(status.into());
                return;
            }
        };
        start_ticket(
            &ui,
            &mut state,
            &*observe,
            &*start,
            settings,
            Request::Read {
                text,
                clicked_at,
                path: read_path.clone(),
                stamp,
            },
        );
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_recording(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        if in_context(&ui)
            && form.get_phase() == DictationPhase::Opening
            && runtime
                .borrow()
                .ticket
                .as_ref()
                .is_some_and(|ticket| ticket.id == id && (ticket.visible)())
        {
            form.set_phase(DictationPhase::Recording);
            form.set_status(
                "Recording. Press Finish within 60 seconds to send audio to Whisper.".into(),
            );
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_reading(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        if in_context(&ui)
            && form.get_phase() == DictationPhase::Preparing
            && runtime
                .borrow()
                .ticket
                .as_ref()
                .is_some_and(|ticket| ticket.id == id && (ticket.visible)())
        {
            form.set_phase(DictationPhase::Reading);
            form.set_status("Reading aloud…".into());
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_stop_reading(move || {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        if matches!(
            form.get_phase(),
            DictationPhase::Preparing | DictationPhase::Reading
        ) {
            invalidate(&form, &mut runtime.borrow_mut(), "Reading stopped.");
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    let finish_path = path.clone();
    form.on_finish(move || {
        let finished_at = Instant::now();
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        let mut state = runtime.borrow_mut();
        if !in_context(&ui) || form.get_phase() != DictationPhase::Recording {
            return;
        }
        let Some(ticket) = &state.ticket else { return };
        let Some(action) = &ticket.pending else {
            return;
        };
        if !(ticket.visible)() {
            invalidate(&form, &mut state, "");
            return;
        }
        match ticket
            .check_settings(&finish_path)
            .and_then(|()| action.finish(finished_at))
        {
            Ok(()) => {
                form.set_phase(DictationPhase::Transcribing);
                form.set_status("Transcribing with Whisper…".into());
            }
            Err(error) => invalidate(&form, &mut state, error),
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    let result_path = path.clone();
    form.on_reaped(move |id, transcript, error| {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        let mut state = runtime.borrow_mut();
        let in_context = !state.shutting_down && in_context(&ui);
        let Some(ticket) = state.ticket.as_mut().filter(|ticket| ticket.id == id) else {
            return;
        };
        let Some(action) = ticket.pending.take() else {
            return;
        };
        action.acknowledge();
        drop(ticket.stop.borrow_mut().take());
        if let Some(status) = ticket.discard_status {
            invalidate(&form, &mut state, status);
        } else if !in_context || !(ticket.visible)() {
            invalidate(&form, &mut state, "");
        } else if !error.is_empty() {
            state.ticket = None;
            form.set_phase(DictationPhase::Idle);
            form.set_status(error);
        } else if let Err(error) = ticket.check_settings(&result_path) {
            invalidate(&form, &mut state, error);
        } else if matches!(ticket.settings, SettingsStamp::Kokoro(_)) {
            invalidate(&form, &mut state, "");
        } else {
            form.set_transcript(transcript);
            form.set_phase(DictationPhase::Review);
            form.set_status("".into());
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_native_hidden(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = runtime.borrow_mut();
        if state.ticket.as_ref().is_some_and(|ticket| ticket.id == id) {
            invalidate_context(&ui.global::<VoiceDictation>(), &mut state);
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_whisper_checked(move |origin| {
        let Some(ui) = weak.upgrade() else { return };
        let mut state = runtime.borrow_mut();
        if state
            .ticket
            .as_ref()
            .is_some_and(|ticket| matches!(&ticket.settings, SettingsStamp::Whisper(saved) if saved != origin.as_str()))
        {
            invalidate(&ui.global::<VoiceDictation>(), &mut state, WHISPER_CHANGED);
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_kokoro_checked(move |enabled, origin, voice| {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoiceDictation>();
        form.set_read_aloud_available(enabled);
        let mut state = runtime.borrow_mut();
        if state.ticket.as_ref().is_some_and(|ticket| {
            matches!(&ticket.settings, SettingsStamp::Kokoro(saved)
                if !enabled || saved.origin != origin.as_str() || saved.voice != voice.as_str())
        }) {
            invalidate(&form, &mut state, KOKORO_CHANGED);
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_invalidate(move || {
        if let Some(ui) = weak.upgrade() {
            invalidate_context(&ui.global::<VoiceDictation>(), &mut runtime.borrow_mut());
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_stop_accepting(move || {
        if let Some(ui) = weak.upgrade() {
            let mut state = runtime.borrow_mut();
            state.shutting_down = true;
            invalidate(&ui.global::<VoiceDictation>(), &mut state, "");
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_cancel_confirmation(move || {
        if let Some(ui) = weak.upgrade() {
            let form = ui.global::<VoiceDictation>();
            clear_confirmation(&form, &mut runtime.borrow_mut());
            form.set_status("".into());
        }
    });

    let weak = ui.as_weak();
    let runtime = Rc::clone(&state);
    form.on_apply(move |choice| {
        if let Some(ui) = weak.upgrade() {
            apply_transcript(&ui, &mut runtime.borrow_mut(), &path, choice);
        }
    });
    VoiceRuntime(state)
}

fn invalidate_context(form: &VoiceDictation<'_>, state: &mut State) {
    state.context_revision = state.context_revision.wrapping_add(1);
    form.set_context_revision(state.context_revision);
    invalidate(form, state, "");
}

fn speech_text(message: &crate::AiMessageRow) -> Result<String, &'static str> {
    use i_slint_core::styled_text::{get_raw_text, raw_text_len};

    if raw_text_len(&message.styled) > MAX_TEXT_BYTES {
        return Err(TEXT_TOO_LONG);
    }
    let plain = get_raw_text(&message.styled);
    Playback::validate_text(&plain)?;
    Ok(plain.into_owned())
}

fn apply_transcript(ui: &AppWindow, state: &mut State, path: &Path, choice: TranscriptAction) {
    let form = ui.global::<VoiceDictation>();
    if state.shutting_down
        || !in_context(ui)
        || !ui.get_ai_local_available()
        || ui.get_ai_local_busy()
        || form.get_phase() != DictationPhase::Review
    {
        return;
    }
    let Some(ticket) = &state.ticket else { return };
    if !(ticket.visible)() {
        invalidate(&form, state, "");
        return;
    }
    if let Err(error) = ticket.check_settings(path) {
        invalidate(&form, state, error);
        return;
    }
    let transcript = form.get_transcript();
    if transcript.trim().is_empty() {
        form.set_status("Enter transcript text before applying it.".into());
        return;
    }
    let draft = ui.get_ai_local_draft();
    if choice == TranscriptAction::UseAsDraft {
        if !draft.is_empty() {
            state.confirming_draft = Some(draft);
            form.set_confirming(true);
            form.set_status("Choose how to apply the transcript to your current draft.".into());
            return;
        }
    } else if state.confirming_draft.as_ref() != Some(&draft) {
        clear_confirmation(&form, state);
        form.set_status(
            "The draft changed. Choose Use as draft to review your options again.".into(),
        );
        return;
    }

    let prefix = if choice == TranscriptAction::Append {
        draft.as_str()
    } else {
        ""
    };
    let separator =
        if !prefix.is_empty() && !prefix.ends_with('\n') && !transcript.starts_with('\n') {
            "\n"
        } else {
            ""
        };
    if prefix.len() + separator.len() + transcript.len() > MAX_MESSAGE_BYTES {
        form.set_status("The resulting draft exceeds 24 KiB. Shorten it before applying.".into());
        return;
    }
    ui.set_ai_local_draft(format!("{prefix}{separator}{transcript}").into());
    invalidate(&form, state, "");
}

#[cfg(all(test, feature = "renderer-software"))]
mod tests {
    use super::*;
    use slint::platform::{self, software_renderer::MinimalSoftwareWindow};
    use std::{
        cell::Cell,
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    const ORIGINAL: &str = "http://127.0.0.1:9100";
    const REPLACEMENT: &str = "http://127.0.0.1:9101";

    struct Headless;

    impl platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "darkboard-headless-voice-{}-{stamp}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.join("voice.json")
        }

        fn save(&self, origin: &str) {
            VoiceSettings::default()
                .with_whisper(origin, true)
                .unwrap()
                .save_to(&self.path())
                .unwrap();
        }

        fn save_both(&self, voice: &str, enabled: bool) {
            VoiceSettings::default()
                .with_whisper(ORIGINAL, true)
                .unwrap()
                .with_kokoro(REPLACEMENT, true, voice, enabled)
                .unwrap()
                .save_to(&self.path())
                .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.path());
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[derive(Default)]
    struct Counts {
        started: Cell<usize>,
        stopped: Cell<usize>,
        finished: Cell<usize>,
        reaped: Cell<usize>,
    }

    struct FakeAction(Rc<Counts>);

    impl Action for FakeAction {
        fn finish(&self, _: Instant) -> Result<(), &'static str> {
            self.0.finished.set(self.0.finished.get() + 1);
            Ok(())
        }

        fn acknowledge(self: Box<Self>) {
            self.0.reaped.set(self.0.reaped.get() + 1);
        }
    }

    struct Observation {
        visible: Rc<Cell<bool>>,
        hide: Box<dyn Fn()>,
    }

    #[derive(Default)]
    struct Fake {
        counts: Rc<Counts>,
        last_id: Cell<i32>,
        observation: RefCell<Option<Observation>>,
        read_text: RefCell<Vec<String>>,
    }

    impl Fake {
        fn wire(self: &Rc<Self>, ui: &AppWindow, path: PathBuf) -> VoiceRuntime {
            let monitor = Rc::clone(self);
            let worker = Rc::clone(self);
            wire_with(
                ui,
                path,
                move |_, hide| {
                    let visible = Rc::new(Cell::new(true));
                    *monitor.observation.borrow_mut() = Some(Observation {
                        visible: Rc::clone(&visible),
                        hide,
                    });
                    Some(Box::new(move || visible.get()))
                },
                move |_, id, _, request, arm| {
                    if let Request::Read { text, .. } = request {
                        worker.read_text.borrow_mut().push(text);
                    }
                    worker.last_id.set(id);
                    worker.counts.started.set(worker.counts.started.get() + 1);
                    let counts = Rc::clone(&worker.counts);
                    let action = Box::new(FakeAction(Rc::clone(&counts)));
                    arm(Box::new(move || {
                        counts.stopped.set(counts.stopped.get() + 1)
                    }));
                    Ok(action)
                },
            )
        }

        fn begin(&self, form: &VoiceDictation<'_>) -> i32 {
            form.invoke_record();
            assert_eq!(
                form.get_phase(),
                DictationPhase::Opening,
                "{}",
                form.get_status()
            );
            let id = self.last_id.get();
            form.invoke_recording(id);
            assert_eq!(form.get_phase(), DictationPhase::Recording);
            id
        }

        fn review(&self, form: &VoiceDictation<'_>, text: &str) {
            let id = self.begin(form);
            form.invoke_finish();
            form.invoke_reaped(id, text.into(), "".into());
            assert_eq!(form.get_phase(), DictationPhase::Review);
        }

        fn hide_then_restore(&self) {
            let slot = self.observation.borrow();
            let observation = slot.as_ref().unwrap();
            observation.visible.set(false);
            (observation.hide)();
            // The desktop window may already be visible again while the old
            // observation remains false and UI delivery is pending.
        }
    }

    fn setup() -> AppWindow {
        platform::set_platform(Box::new(Headless)).unwrap();
        let ui = AppWindow::new().unwrap();
        ui.set_dashboard_visible(true);
        ui.set_selected_tab("AI".into());
        ui.set_ai_local_available(true);
        ui
    }

    fn show_replies(ui: &AppWindow) {
        let rows = [
            crate::ai_message_row(true, "Private draft from earlier".to_owned()),
            crate::ai_message_row(
                false,
                "**Selected** [reply](https://example.test/hidden)".to_owned(),
            ),
            crate::ai_message_row(false, "Different completed reply".to_owned()),
            crate::ai_message_row(false, "é".repeat(1001)),
        ];
        ui.set_ai_messages(slint::ModelRc::new(slint::VecModel::from(rows.to_vec())));
    }

    fn read_row(ui: &AppWindow, row: i32) {
        let voice = ui.global::<VoiceDictation>();
        let body = ui.get_ai_messages().row_data(row as usize).unwrap().body;
        voice.invoke_read_aloud(voice.get_context_revision(), row, body);
    }

    #[test]
    fn ai_voice_read_aloud_uses_only_the_selected_completed_local_reply() {
        let fixture = Fixture::new();
        fixture.save_both("af_heart", true);
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        assert!(voice.get_read_aloud_available());
        ui.set_ai_local_draft("unsent draft".into());
        ui.set_ai_attachment_text("attachment".into());
        ui.set_ai_web_enabled(true);
        ui.set_ai_tools_enabled(true);
        show_replies(&ui);
        ui.set_ai_failed_reply("Failed reply".into());
        ui.set_ai_local_busy(true);
        platform::update_timers_and_animations();
        assert_eq!(fake.counts.started.get(), 0);

        let old_revision = voice.get_context_revision();
        voice.invoke_invalidate();
        let body = ui.get_ai_messages().row_data(1).unwrap().body;
        voice.invoke_read_aloud(old_revision, 1, body);
        let revision = voice.get_context_revision();
        read_row(&ui, 0);
        voice.invoke_read_aloud(revision, 1, "Failed reply".into());
        voice.invoke_read_aloud(revision, 4, "Pending reply".into());
        ui.set_ai_provider_local(false);
        read_row(&ui, 1);
        ui.set_ai_provider_local(true);
        read_row(&ui, 3);
        assert_eq!(voice.get_status(), TEXT_TOO_LONG);
        assert_eq!(fake.counts.started.get(), 0);

        read_row(&ui, 1);
        assert_eq!(&*fake.read_text.borrow(), &["Selected reply"]);
        assert_eq!(voice.get_phase(), DictationPhase::Preparing);
        let id = fake.last_id.get();
        voice.invoke_stop_reading();
        voice.invoke_reading(id);
        voice.invoke_reaped(id - 1, "".into(), "".into());
        read_row(&ui, 2);
        voice.invoke_record();
        assert_eq!(voice.get_phase(), DictationPhase::Stopping);
        assert_eq!(fake.counts.started.get(), 1);
        assert_eq!(fake.counts.stopped.get(), 1);
        assert_eq!(fake.counts.reaped.get(), 0);
        voice.invoke_reaped(id, "".into(), "".into());
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        assert_eq!(voice.get_status(), "Reading stopped.");

        read_row(&ui, 2);
        let id = fake.last_id.get();
        voice.invoke_reading(id);
        assert_eq!(voice.get_phase(), DictationPhase::Reading);
        voice.invoke_stop_reading();
        assert_eq!(fake.counts.stopped.get(), 2);
        voice.invoke_reaped(id, "".into(), "".into());
        let id = fake.begin(&voice);
        read_row(&ui, 2);
        assert_eq!(fake.counts.started.get(), 3);
        voice.invoke_invalidate();
        voice.invoke_reaped(id, "".into(), "".into());
        read_row(&ui, 2);
        voice.invoke_reaped(fake.last_id.get(), "".into(), "".into());
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        assert!(voice.get_transcript().is_empty());
        assert_eq!(ui.get_ai_local_draft(), "unsent draft");
        assert_eq!(ui.get_ai_attachment_text(), "attachment");
        assert!(ui.get_ai_local_busy() && ui.get_ai_web_enabled() && ui.get_ai_tools_enabled());
        runtime.shutdown(&ui);
    }

    #[test]
    fn ai_voice_read_aloud_rechecks_consent_and_cancels_on_settings_or_native_hide() {
        let fixture = Fixture::new();
        fixture.save_both("af_heart", false);
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        let preferences = ui.global::<crate::VoicePreferences>();
        crate::ai_voice_preferences::wire(&ui, fixture.path());
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        assert!(!voice.get_read_aloud_available());
        show_replies(&ui);
        read_row(&ui, 1);
        assert_eq!(voice.get_status(), KOKORO_REQUIRED);
        assert_eq!(fake.counts.started.get(), 0);

        preferences.invoke_load_requested();
        preferences.set_read_aloud(true);
        preferences.invoke_save_kokoro(false);
        assert!(voice.get_read_aloud_available());
        read_row(&ui, 1);
        let id = fake.last_id.get();
        preferences.invoke_save_kokoro(false);
        preferences.invoke_save_whisper(true);
        assert_eq!(fake.counts.stopped.get(), 0);
        preferences.set_kokoro_voice_id("af_bella".into());
        preferences.invoke_save_kokoro(false);
        assert_eq!(fake.counts.stopped.get(), 1);
        voice.invoke_reaped(id, "".into(), "".into());
        assert_eq!(voice.get_status(), KOKORO_CHANGED);

        read_row(&ui, 1);
        let id = fake.last_id.get();
        fake.hide_then_restore();
        assert!(ui.get_dashboard_visible());
        assert_eq!(fake.counts.stopped.get(), 2);
        voice.invoke_reading(id);
        assert_ne!(voice.get_phase(), DictationPhase::Reading);
        voice.invoke_reaped(id, "".into(), "".into());
        assert!(voice.get_status().is_empty());
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        read_row(&ui, 1);
        preferences.invoke_save_kokoro(true);
        assert!(!voice.get_read_aloud_available());
        assert_eq!(fake.counts.stopped.get(), 3);
        runtime.shutdown(&ui);
    }

    #[test]
    fn ai_voice_opening_ai_settings_stops_synthesis_and_playback() {
        let fixture = Fixture::new();
        fixture.save_both("af_heart", true);
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        show_replies(&ui);
        ui.set_ai_local_draft("Unsent draft".into());
        ui.set_ai_local_busy(true);
        platform::update_timers_and_animations();

        for (index, phase) in [DictationPhase::Preparing, DictationPhase::Reading]
            .into_iter()
            .enumerate()
        {
            read_row(&ui, 1);
            let id = fake.last_id.get();
            if phase == DictationPhase::Reading {
                voice.invoke_reading(id);
            }
            assert_eq!(voice.get_phase(), phase);

            ui.set_ai_config_open(true);
            platform::update_timers_and_animations();
            assert_eq!(voice.get_phase(), DictationPhase::Stopping);
            assert_eq!(fake.counts.stopped.get(), index + 1);
            assert_eq!(fake.counts.reaped.get(), index);
            voice.invoke_reading(id);
            assert_eq!(voice.get_phase(), DictationPhase::Stopping);

            voice.invoke_reaped(id, "".into(), "".into());
            assert_eq!(voice.get_status(), "Reading stopped.");
            read_row(&ui, 1);
            assert_eq!(fake.counts.started.get(), index + 1);
            ui.set_ai_config_open(false);
            platform::update_timers_and_animations();
            assert_eq!(voice.get_phase(), DictationPhase::Idle);
            assert_eq!(fake.counts.started.get(), index + 1);
        }

        assert_eq!(ui.get_ai_local_draft(), "Unsent draft");
        assert!(ui.get_ai_local_busy());
        runtime.shutdown(&ui);
    }

    #[test]
    fn ai_voice_kokoro_snapshot_rejects_external_service_changes() {
        let fixture = Fixture::new();
        fixture.save_both("af_heart", true);
        let path = fixture.path();
        let original = VoiceSettings::load_from(&path).unwrap();
        let snapshot = KokoroSettings::from_saved(&original).unwrap();
        assert_eq!(snapshot.check(&path), Ok(()));
        original
            .with_whisper("", false)
            .unwrap()
            .save_to(&path)
            .unwrap();
        assert_eq!(snapshot.check(&path), Ok(()));

        for (origin, approved, voice, enabled) in [
            (ORIGINAL, true, "af_heart", true),
            (REPLACEMENT, true, "af_bella", true),
            (REPLACEMENT, true, "af_heart", false),
            ("", false, "", false),
        ] {
            original
                .with_kokoro(origin, approved, voice, enabled)
                .unwrap()
                .save_to(&path)
                .unwrap();
            assert_eq!(snapshot.check(&path), Err(KOKORO_CHANGED));
        }
    }

    #[test]
    fn ai_voice_composer_requires_explicit_current_draft_application() {
        let fixture = Fixture::new();
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        assert!(!voice.get_available());
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        assert!(voice.get_available());
        voice.invoke_record();
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        assert_eq!(voice.get_status(), WHISPER_REQUIRED);
        fixture.save(ORIGINAL);

        let sends = Rc::new(Cell::new(0));
        let send_count = Rc::clone(&sends);
        ui.on_ai_send(move || send_count.set(send_count.get() + 1));
        ui.set_prompt_text("other provider".into());
        ui.set_ai_attachment_text("attachment".into());
        ui.set_ai_web_enabled(true);
        ui.set_ai_tools_enabled(true);
        fake.review(&voice, "original transcript");
        voice.invoke_reaped(99, "stale result".into(), "".into());
        assert_eq!(voice.get_transcript(), "original transcript");
        voice.set_transcript("edited transcript".into());
        assert!(ui.get_ai_local_draft().is_empty());
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        assert_eq!(ui.get_ai_local_draft(), "edited transcript");
        assert_eq!(voice.get_phase(), DictationPhase::Idle);

        fake.review(&voice, "more words");
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        assert!(voice.get_confirming());
        ui.set_ai_local_draft("new draft".into());
        voice.invoke_apply(TranscriptAction::Replace);
        assert_eq!(ui.get_ai_local_draft(), "new draft");
        assert!(!voice.get_confirming());
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        voice.invoke_cancel_confirmation();
        assert!(!voice.get_confirming());
        assert_eq!(voice.get_transcript(), "more words");
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        ui.set_ai_local_busy(true);
        voice.invoke_apply(TranscriptAction::Append);
        assert_eq!(ui.get_ai_local_draft(), "new draft");
        ui.set_ai_local_busy(false);
        voice.invoke_apply(TranscriptAction::Append);
        assert_eq!(ui.get_ai_local_draft(), "new draft\nmore words");

        fake.review(&voice, &"é".repeat(MAX_MESSAGE_BYTES / 2));
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        voice.invoke_apply(TranscriptAction::Append);
        assert_eq!(ui.get_ai_local_draft(), "new draft\nmore words");
        assert_eq!(voice.get_transcript().len(), MAX_MESSAGE_BYTES);
        assert!(voice.get_status().contains("exceeds 24 KiB"));
        voice.set_transcript("replacement".into());
        voice.invoke_apply(TranscriptAction::Replace);
        assert_eq!(ui.get_ai_local_draft(), "replacement");

        for change_context in [
            |ui: &AppWindow| ui.set_ai_provider_local(false),
            |ui: &AppWindow| ui.set_selected_tab("Dashboard".into()),
            |ui: &AppWindow| ui.set_dashboard_visible(false),
        ] {
            // Slint batches changed handlers. Establish the visible Local
            // state before testing each transition and dispatch its handlers.
            platform::update_timers_and_animations();
            fake.review(&voice, "discard this transcript");
            change_context(&ui);
            voice.invoke_apply(TranscriptAction::UseAsDraft);
            assert_eq!(ui.get_ai_local_draft(), "replacement");
            platform::update_timers_and_animations();
            assert_eq!(voice.get_phase(), DictationPhase::Idle);
            assert!(voice.get_transcript().is_empty());
            ui.set_ai_provider_local(true);
            ui.set_selected_tab("AI".into());
            ui.set_dashboard_visible(true);
        }
        assert_eq!(ui.get_prompt_text(), "other provider");
        assert_eq!(ui.get_ai_attachment_text(), "attachment");
        assert!(ui.get_ai_web_enabled());
        assert!(ui.get_ai_tools_enabled());
        assert_eq!(sends.get(), 0);
        runtime.shutdown(&ui);
    }

    #[test]
    fn ai_voice_context_cancellation_keeps_ticket_until_matching_reap() {
        let fixture = Fixture::new();
        fixture.save(ORIGINAL);
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        platform::update_timers_and_animations();
        let id = fake.begin(&voice);
        ui.set_ai_provider_local(false);
        platform::update_timers_and_animations();
        assert_eq!(fake.counts.stopped.get(), 1);
        assert_eq!(voice.get_phase(), DictationPhase::Stopping);
        ui.set_ai_provider_local(true);
        voice.invoke_reaped(id - 1, "wrong ticket".into(), "".into());
        voice.invoke_record();
        assert_eq!(fake.counts.started.get(), 1);
        assert_eq!(fake.counts.reaped.get(), 0);

        voice.invoke_reaped(id, "cancelled ticket".into(), "".into());
        assert_eq!(fake.counts.reaped.get(), 1);
        assert!(voice.get_transcript().is_empty());
        let next = fake.begin(&voice);
        assert_ne!(next, id);
        voice.invoke_native_hidden(id);
        assert_eq!(fake.counts.stopped.get(), 1);
        assert_eq!(voice.get_phase(), DictationPhase::Recording);
        runtime.shutdown(&ui);
        assert_eq!(fake.counts.stopped.get(), 2);
    }

    #[test]
    fn ai_voice_native_hide_stops_before_ui_delivery_and_blocks_stale_review() {
        let fixture = Fixture::new();
        fixture.save(ORIGINAL);
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        let id = fake.begin(&voice);
        voice.invoke_finish();
        fake.hide_then_restore();
        assert!(ui.get_dashboard_visible());
        assert_eq!(fake.counts.stopped.get(), 1);
        voice.invoke_reaped(id, "late transcript".into(), "".into());
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        assert!(voice.get_transcript().is_empty());
        fake.review(&voice, "review from the old visible interval");
        fake.hide_then_restore();
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        assert!(ui.get_ai_local_draft().is_empty());
        assert!(voice.get_transcript().is_empty());
        runtime.shutdown(&ui);
    }

    #[test]
    fn ai_voice_saved_whisper_is_compared_to_ticket_and_rechecked_on_use() {
        let fixture = Fixture::new();
        fixture.save(ORIGINAL);
        let ui = setup();
        let voice = ui.global::<VoiceDictation>();
        let preferences = ui.global::<crate::VoicePreferences>();
        crate::ai_voice_preferences::wire(&ui, fixture.path());
        let fake = Rc::new(Fake::default());
        let runtime = fake.wire(&ui, fixture.path());
        let id = fake.begin(&voice);
        preferences.set_whisper_origin(ORIGINAL.into());
        preferences.invoke_save_whisper(false);
        assert_eq!(fake.counts.stopped.get(), 0);

        fixture.save(REPLACEMENT);
        preferences.set_whisper_origin("invalid".into());
        preferences.invoke_save_whisper(false);
        assert_eq!(fake.counts.stopped.get(), 0);
        // The disk already has the replacement, but this save differs from
        // the original approved address held by the action.
        preferences.set_whisper_origin(REPLACEMENT.into());
        preferences.invoke_save_whisper(false);
        assert_eq!(fake.counts.stopped.get(), 1);
        assert_eq!(voice.get_phase(), DictationPhase::Stopping);
        voice.invoke_reaped(id, "stale after save".into(), "".into());
        assert!(voice.get_transcript().is_empty());

        let id = fake.begin(&voice);
        fixture.save(ORIGINAL);
        voice.invoke_finish();
        assert_eq!(fake.counts.finished.get(), 0);
        assert_eq!(fake.counts.stopped.get(), 2);
        voice.invoke_reaped(id, "".into(), "cancelled".into());

        let id = fake.begin(&voice);
        voice.invoke_finish();
        fixture.save(REPLACEMENT);
        voice.invoke_reaped(id, "stale after external edit".into(), "".into());
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        assert!(voice.get_transcript().is_empty());
        assert_eq!(voice.get_status(), WHISPER_CHANGED);

        fake.review(&voice, "review before external edit");
        fixture.save(ORIGINAL);
        voice.invoke_apply(TranscriptAction::UseAsDraft);
        assert!(ui.get_ai_local_draft().is_empty());
        assert!(voice.get_transcript().is_empty());
        runtime.shutdown(&ui);
    }

    #[test]
    fn ai_voice_record_fails_closed_without_a_native_window() {
        let fixture = Fixture::new();
        fixture.save(ORIGINAL);
        let ui = setup();
        let runtime = wire(&ui, fixture.path());
        let voice = ui.global::<VoiceDictation>();
        voice.invoke_record();
        assert_eq!(voice.get_phase(), DictationPhase::Idle);
        assert!(
            voice
                .get_status()
                .contains("visible, monitored dashboard window")
        );
        assert!(runtime.0.borrow().ticket.is_none());
        runtime.shutdown(&ui);
    }
}
