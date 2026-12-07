use std::path::{Path, PathBuf};

use darkboard_poc::ai_voice_settings::{SettingsError, VoiceSettings};
use slint::ComponentHandle;

use crate::{AppWindow, VoiceDictation, VoicePreferences};

fn show_whisper(form: &VoicePreferences<'_>, settings: &VoiceSettings) {
    form.set_whisper_origin(settings.whisper_origin().unwrap_or_default().into());
    form.set_whisper_approval("".into());
}

fn show_kokoro(form: &VoicePreferences<'_>, settings: &VoiceSettings) {
    form.set_kokoro_origin(settings.kokoro_origin().unwrap_or_default().into());
    form.set_kokoro_approval("".into());
    form.set_kokoro_voice_id(settings.kokoro_voice_id().into());
    form.set_read_aloud(settings.read_aloud());
}

fn save(
    path: &Path,
    edit: impl FnOnce(&VoiceSettings) -> Result<VoiceSettings, SettingsError>,
) -> Result<VoiceSettings, SettingsError> {
    let updated = edit(&VoiceSettings::load_from(path)?)?;
    updated.save_to(path)?;
    Ok(updated)
}

fn publish_saved(ui: &AppWindow, settings: &VoiceSettings) {
    let runtime = ui.global::<VoiceDictation>();
    runtime.invoke_whisper_checked(settings.whisper_origin().unwrap_or_default().into());
    runtime.invoke_kokoro_checked(
        settings.read_aloud(),
        settings.kokoro_origin().unwrap_or_default().into(),
        settings.kokoro_voice_id().into(),
    );
}

pub(super) fn wire(ui: &AppWindow, path: PathBuf) {
    let form = ui.global::<VoicePreferences>();
    form.set_available(true);
    let weak = ui.as_weak();
    let load_path = path.clone();
    form.on_load_requested(move || {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoicePreferences>();
        form.set_whisper_status("".into());
        form.set_kokoro_status("".into());
        let (settings, status) = match VoiceSettings::load_from(&load_path) {
            Ok(settings) => (settings, String::new()),
            Err(error) => (
                VoiceSettings::default(),
                format!("Could not load voice preferences. {error}"),
            ),
        };
        publish_saved(&ui, &settings);
        show_whisper(&form, &settings);
        show_kokoro(&form, &settings);
        form.set_load_status(status.into());
    });

    let weak = ui.as_weak();
    let whisper_path = path.clone();
    form.on_save_whisper(move |clear| {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoicePreferences>();
        let origin = form.get_whisper_origin();
        let approved = form.get_whisper_approval() == origin;
        let result = save(&whisper_path, |settings| {
            if clear {
                settings.with_whisper("", false)
            } else {
                settings.with_whisper(origin.as_str(), approved)
            }
        });
        let status = match result {
            Ok(settings) => {
                publish_saved(&ui, &settings);
                show_whisper(&form, &settings);
                form.set_load_status("".into());
                if settings.whisper_origin().is_some() {
                    "Whisper settings saved."
                } else {
                    "Whisper address cleared."
                }
                .to_owned()
            }
            Err(error) => format!("Whisper settings were not saved. {error}"),
        };
        form.set_whisper_status(status.into());
    });

    let weak = ui.as_weak();
    form.on_save_kokoro(move |clear| {
        let Some(ui) = weak.upgrade() else { return };
        let form = ui.global::<VoicePreferences>();
        let origin = form.get_kokoro_origin();
        let approved = form.get_kokoro_approval() == origin;
        let result = save(&path, |settings| {
            if clear {
                settings.with_kokoro("", false, "", false)
            } else {
                settings.with_kokoro(
                    origin.as_str(),
                    approved,
                    form.get_kokoro_voice_id().as_str(),
                    form.get_read_aloud(),
                )
            }
        });
        let status = match result {
            Ok(settings) => {
                publish_saved(&ui, &settings);
                show_kokoro(&form, &settings);
                form.set_load_status("".into());
                if settings.kokoro_origin().is_some() {
                    "Kokoro settings saved."
                } else {
                    "Kokoro address cleared."
                }
                .to_owned()
            }
            Err(error) => format!("Kokoro settings were not saved. {error}"),
        };
        form.set_kokoro_status(status.into());
    });
}

#[cfg(all(test, feature = "renderer-software"))]
mod tests {
    use super::*;
    use slint::platform::{self, software_renderer::MinimalSoftwareWindow};
    use std::{
        cell::RefCell,
        fs,
        os::windows::fs::OpenOptionsExt,
        rc::Rc,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Headless;

    impl platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }
    }

    struct TestDirectory(PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("voice.json"));
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn callbacks_preserve_saved_settings_on_error_and_reload_successful_changes() {
        platform::set_platform(Box::new(Headless)).unwrap();
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = TestDirectory(std::env::temp_dir().join(format!(
            "darkboard-voice-preferences-{}-{stamp}",
            std::process::id(),
        )));
        fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join("voice.json");
        let ui = AppWindow::new().unwrap();
        let form = ui.global::<VoicePreferences>();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let origins = Rc::clone(&observed);
        ui.global::<VoiceDictation>()
            .on_whisper_checked(move |origin| origins.borrow_mut().push(origin.to_string()));
        assert!(!form.get_available());
        wire(&ui, path.clone());
        assert!(form.get_available());
        form.invoke_load_requested();
        assert!(!form.get_read_aloud());
        assert!(!path.exists());

        let original = "http://127.0.0.1:9100";
        let replacement = "http://127.0.0.1:9101";
        let kokoro = "http://127.0.0.1:9200";
        form.set_whisper_origin(original.into());
        form.set_whisper_approval(original.into());
        assert!(!path.exists());
        form.invoke_save_whisper(false);
        assert_eq!(form.get_whisper_status(), "Whisper settings saved.");
        assert_eq!(&*observed.borrow(), &["", original]);
        form.invoke_save_whisper(false);
        assert_eq!(&*observed.borrow(), &["", original, original]);
        let whisper_only = fs::read(&path).unwrap();

        form.set_whisper_origin(replacement.into());
        form.set_whisper_approval(original.into());
        form.invoke_save_whisper(false);
        assert!(
            form.get_whisper_status()
                .contains("Approve unencrypted HTTP")
        );
        assert_eq!(fs::read(&path).unwrap(), whisper_only);

        form.set_kokoro_origin(kokoro.into());
        form.set_kokoro_approval(kokoro.into());
        form.set_kokoro_voice_id("af_heart".into());
        form.set_read_aloud(true);
        form.invoke_save_kokoro(false);
        assert_eq!(form.get_kokoro_status(), "Kokoro settings saved.");
        assert_eq!(form.get_whisper_origin(), replacement);
        assert_eq!(form.get_whisper_approval(), original);

        let saved = fs::read(&path).unwrap();
        let guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ allows loading and blocks replacement.
            .open(&path)
            .unwrap();
        form.set_whisper_approval(replacement.into());
        form.invoke_save_whisper(false);
        assert!(
            form.get_whisper_status()
                .contains("Could not save voice.json")
        );
        drop(guard);
        assert_eq!(fs::read(&path).unwrap(), saved);
        assert_eq!(form.get_whisper_origin(), replacement);
        assert_eq!(&*observed.borrow(), &["", original, original, original]);

        form.invoke_load_requested();
        assert_eq!(form.get_whisper_origin(), original);
        assert!(form.get_whisper_approval().is_empty());
        assert_eq!(form.get_kokoro_origin(), kokoro);
        assert_eq!(form.get_kokoro_voice_id(), "af_heart");
        assert!(form.get_read_aloud());
        form.set_read_aloud(false);
        form.invoke_save_kokoro(false);
        assert_eq!(form.get_kokoro_status(), "Kokoro settings saved.");
        assert!(!VoiceSettings::load_from(&path).unwrap().read_aloud());

        form.invoke_save_kokoro(true);
        form.invoke_load_requested();
        assert_eq!(form.get_whisper_origin(), original);
        assert!(form.get_kokoro_origin().is_empty());
        assert!(form.get_kokoro_voice_id().is_empty());
        assert!(!form.get_read_aloud());
        form.invoke_save_whisper(true);
        assert!(form.get_whisper_origin().is_empty());
        assert_eq!(
            &*observed.borrow(),
            &[
                "", original, original, original, original, original, original, original, ""
            ],
        );
    }
}
