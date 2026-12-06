//! Device-local preferences and transition detection for notification sounds.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::settings;

const MAX_FILE_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SoundEvent {
    Reminder,
    WaterReminder,
    Timer,
    AiApproval,
    AiCompletion,
    AiError,
    SystemAlert,
    HomeLab,
}

impl SoundEvent {
    pub const ALL: [Self; 8] = [
        Self::Reminder,
        Self::WaterReminder,
        Self::Timer,
        Self::AiApproval,
        Self::AiCompletion,
        Self::AiError,
        Self::SystemAlert,
        Self::HomeLab,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Reminder => "reminders",
            Self::WaterReminder => "water",
            Self::Timer => "timer",
            Self::AiApproval => "ai-approval",
            Self::AiCompletion => "ai-completion",
            Self::AiError => "ai-error",
            Self::SystemAlert => "system-alerts",
            Self::HomeLab => "home-lab",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Reminder => "Scheduled reminders",
            Self::WaterReminder => "Water reminders",
            Self::Timer => "Timer completion",
            Self::AiApproval => "AI approval requests",
            Self::AiCompletion => "AI completion",
            Self::AiError => "AI errors",
            Self::SystemAlert => "System alerts",
            Self::HomeLab => "Home Lab changes",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.id() == id)
    }

    fn default_enabled(self) -> bool {
        !matches!(self, Self::SystemAlert | Self::HomeLab)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct SoundPreferences {
    master_enabled: bool,
    events: BTreeMap<String, bool>,
}

impl Default for SoundPreferences {
    fn default() -> Self {
        Self {
            master_enabled: true,
            events: BTreeMap::new(),
        }
    }
}

impl SoundPreferences {
    pub fn path() -> PathBuf {
        settings::settings_path().with_file_name("notification-sounds.json")
    }

    pub fn load() -> io::Result<Self> {
        Self::load_from(&Self::path())
    }

    fn load_from(path: &Path) -> io::Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "notification sound preferences file is too large",
            ));
        }
        serde_json::from_slice(&bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &Path) -> io::Result<()> {
        settings::write_json_atomic(path, self)
    }

    pub fn master_enabled(&self) -> bool {
        self.master_enabled
    }

    pub fn set_master_enabled(&mut self, enabled: bool) {
        self.master_enabled = enabled;
    }

    pub fn is_enabled(&self, event: SoundEvent) -> bool {
        self.is_enabled_with_fallback(event, event.default_enabled())
    }

    /// Keep an existing feature's mute choice until a preference has explicitly been saved.
    pub fn is_enabled_with_fallback(&self, event: SoundEvent, fallback: bool) -> bool {
        self.events.get(event.id()).copied().unwrap_or(fallback)
    }

    pub fn set_enabled(&mut self, event: SoundEvent, enabled: bool) {
        self.events.insert(event.id().into(), enabled);
    }

    pub fn should_play(&self, event: SoundEvent) -> bool {
        self.master_enabled && self.is_enabled(event)
    }

    pub fn should_play_with_fallback(&self, event: SoundEvent, fallback: bool) -> bool {
        self.master_enabled && self.is_enabled_with_fallback(event, fallback)
    }
}

pub struct StateTransitions<K, S> {
    known: BTreeMap<K, S>,
}

impl<K, S> Default for StateTransitions<K, S> {
    fn default() -> Self {
        Self {
            known: BTreeMap::new(),
        }
    }
}

impl<K: Ord, S: Copy + Eq> StateTransitions<K, S> {
    /// Establish a silent baseline, then return each change between known states.
    /// Pending, stale, or unavailable observations can be supplied as None.
    pub fn observe(&mut self, key: K, state: Option<S>) -> Option<(S, S)> {
        let state = state?;
        self.known
            .insert(key, state)
            .filter(|previous| *previous != state)
            .map(|previous| (previous, state))
    }

    pub fn retain(&mut self, keep: impl FnMut(&K, &mut S) -> bool) {
        self.known.retain(keep);
    }
}

#[cfg(test)]
mod tests {
    use super::{SoundEvent, SoundPreferences, StateTransitions};

    #[test]
    fn saved_mute_preserves_per_event_choices_and_legacy_fallbacks() {
        let path = std::env::temp_dir().join(format!(
            "darkboard-sound-preferences-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut settings = SoundPreferences::load_from(&path).unwrap();
        assert!(!settings.should_play(SoundEvent::SystemAlert));
        assert!(settings.should_play(SoundEvent::AiApproval));
        assert!(!settings.should_play_with_fallback(SoundEvent::Reminder, false));

        settings.set_enabled(SoundEvent::SystemAlert, true);
        settings.set_enabled(SoundEvent::Reminder, true);
        settings.set_master_enabled(false);
        settings.save_to(&path).unwrap();

        let mut restored = SoundPreferences::load_from(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(restored.is_enabled(SoundEvent::SystemAlert));
        assert!(!restored.should_play(SoundEvent::SystemAlert));
        restored.set_master_enabled(true);
        assert!(restored.should_play(SoundEvent::SystemAlert));
        assert!(restored.should_play_with_fallback(SoundEvent::Reminder, false));
        assert!(!restored.should_play_with_fallback(SoundEvent::WaterReminder, false));
    }

    #[test]
    fn transitions_skip_baselines_repeats_and_unknown_observations() {
        let mut transitions = StateTransitions::default();
        assert_eq!(transitions.observe("service", Some(true)), None);
        assert_eq!(transitions.observe("service", None), None);
        assert_eq!(transitions.observe("service", Some(true)), None);
        assert_eq!(
            transitions.observe("service", Some(false)),
            Some((true, false))
        );
        assert_eq!(transitions.observe("service", Some(false)), None);
        assert_eq!(transitions.observe("other", Some(false)), None);
        assert_eq!(
            transitions.observe("service", Some(true)),
            Some((false, true))
        );
        transitions.retain(|key, _| *key != "service");
        assert_eq!(transitions.observe("service", Some(false)), None);
    }
}
