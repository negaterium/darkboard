//! Local daily water intake and reminder state.

use serde::{Deserialize, Serialize};
use std::{io, path::{Path, PathBuf}};

const SCHEMA_VERSION: u32 = 1;
const MIN_GOAL_ML: u32 = 250;
const MAX_GOAL_ML: u32 = 10_000;
const MAX_ENTRY_ML: u32 = 2_000;
const MAX_ENTRIES: usize = 128;
const REMINDER_INTERVALS: [u16; 6] = [15, 30, 45, 60, 90, 120];
const SNOOZE_MINUTES: u64 = 15;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WaterEntry {
    pub amount_ml: u32,
    pub time: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct WaterTracker {
    schema_version: u32,
    day: String,
    goal_ml: u32,
    reminder_interval_minutes: u16,
    reminders_enabled: bool,
    sound_enabled: bool,
    next_reminder_at_ms: Option<u64>,
    entries: Vec<WaterEntry>,
}

impl Default for WaterTracker {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            day: String::new(),
            goal_ml: 2_000,
            reminder_interval_minutes: 60,
            reminders_enabled: false,
            sound_enabled: true,
            next_reminder_at_ms: None,
            entries: Vec::new(),
        }
    }
}

impl WaterTracker {
    pub fn load(path: &Path, today: &str, now_ms: u64) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut tracker: Self = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid water tracker: {error}"))
        })?;
        if tracker.schema_version > SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("water tracker schema {} is newer than {SCHEMA_VERSION}", tracker.schema_version),
            ));
        }
        tracker.sanitize();
        tracker.ensure_today(today, now_ms);
        Ok(tracker)
    }

    pub fn load_or_default(path: &Path, today: &str, now_ms: u64) -> Self {
        Self::load(path, today, now_ms).unwrap_or_else(|_| {
            let mut tracker = Self::default();
            tracker.ensure_today(today, now_ms);
            tracker
        })
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        crate::settings::write_json_atomic(path, self)
    }

    pub fn path() -> PathBuf {
        crate::settings::settings_path().with_file_name("water-reminders.json")
    }

    pub fn goal_ml(&self) -> u32 { self.goal_ml }
    pub fn reminder_interval_minutes(&self) -> u16 { self.reminder_interval_minutes }
    pub fn reminders_enabled(&self) -> bool { self.reminders_enabled }
    pub fn sound_enabled(&self) -> bool { self.sound_enabled }
    pub fn entries(&self) -> &[WaterEntry] { &self.entries }

    pub fn total_ml(&self) -> u32 {
        self.entries.iter().fold(0_u32, |total, entry| total.saturating_add(entry.amount_ml))
    }

    pub fn progress(&self) -> f32 {
        (self.total_ml() as f32 / self.goal_ml as f32).clamp(0.0, 1.0)
    }

    pub fn ensure_today(&mut self, today: &str, now_ms: u64) -> bool {
        let mut changed = false;
        if self.day != today {
            self.day = today.to_string();
            self.entries.clear();
            self.next_reminder_at_ms = None;
            changed = true;
        }
        if self.total_ml() >= self.goal_ml {
            if self.next_reminder_at_ms.take().is_some() { changed = true; }
        } else if self.reminders_enabled && self.next_reminder_at_ms.is_none() {
            self.schedule_after(now_ms, self.reminder_interval_minutes);
            changed = true;
        }
        changed
    }

    pub fn log(&mut self, amount_ml: u32, time: &str, now_ms: u64) -> Result<(), &'static str> {
        if !(25..=MAX_ENTRY_ML).contains(&amount_ml) {
            return Err("Enter an amount from 25 to 2,000 mL");
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.remove(0);
        }
        let time = time.trim();
        self.entries.push(WaterEntry {
            amount_ml,
            time: if time.len() <= 16 && !time.chars().any(char::is_control) { time.to_string() } else { "Now".to_string() },
        });
        if self.total_ml() >= self.goal_ml {
            self.next_reminder_at_ms = None;
        } else if self.reminders_enabled {
            self.schedule_after(now_ms, self.reminder_interval_minutes);
        }
        Ok(())
    }

    pub fn undo(&mut self, now_ms: u64) -> bool {
        if self.entries.pop().is_none() { return false; }
        if self.reminders_enabled && self.total_ml() < self.goal_ml {
            self.schedule_after(now_ms, self.reminder_interval_minutes);
        }
        true
    }

    pub fn adjust_goal(&mut self, delta_ml: i32, now_ms: u64) {
        self.goal_ml = (i64::from(self.goal_ml) + i64::from(delta_ml))
            .clamp(i64::from(MIN_GOAL_ML), i64::from(MAX_GOAL_ML)) as u32;
        self.update_schedule_after_goal(now_ms);
    }

    pub fn set_reminder_interval(&mut self, minutes: u16, now_ms: u64) -> Result<(), &'static str> {
        if !REMINDER_INTERVALS.contains(&minutes) {
            return Err("Choose a reminder interval from the list");
        }
        self.reminder_interval_minutes = minutes;
        if self.reminders_enabled && self.total_ml() < self.goal_ml {
            self.schedule_after(now_ms, minutes);
        }
        Ok(())
    }

    pub fn set_reminders_enabled(&mut self, enabled: bool, now_ms: u64) {
        self.reminders_enabled = enabled;
        if enabled && self.total_ml() < self.goal_ml {
            self.schedule_after(now_ms, self.reminder_interval_minutes);
        } else {
            self.next_reminder_at_ms = None;
        }
    }

    pub fn toggle_sound(&mut self) { self.sound_enabled = !self.sound_enabled; }

    pub fn snooze(&mut self, now_ms: u64) -> bool {
        if !self.reminders_enabled || self.total_ml() >= self.goal_ml { return false; }
        self.schedule_after(now_ms, SNOOZE_MINUTES as u16);
        true
    }

    /// Returns true once when a reminder becomes due, then schedules the next interval.
    pub fn tick(&mut self, today: &str, now_ms: u64) -> TickResult {
        let day_changed = self.ensure_today(today, now_ms);
        if !self.reminders_enabled || self.total_ml() >= self.goal_ml {
            return TickResult { day_changed, reminder_due: false };
        }
        let reminder_due = self.next_reminder_at_ms.is_some_and(|due| now_ms >= due);
        if reminder_due {
            self.schedule_after(now_ms, self.reminder_interval_minutes);
        }
        TickResult { day_changed, reminder_due }
    }

    pub fn reminder_status(&self, now_ms: u64) -> String {
        if !self.reminders_enabled { return "Reminders off".to_string(); }
        if self.total_ml() >= self.goal_ml { return "Daily goal reached · reminders paused".to_string(); }
        let Some(next) = self.next_reminder_at_ms else {
            return format!("Every {} min", self.reminder_interval_minutes);
        };
        if next <= now_ms { return "Water reminder due".to_string(); }
        let minutes = next.saturating_sub(now_ms).saturating_add(59_999) / 60_000;
        format!("Every {} min · next in {minutes} min", self.reminder_interval_minutes)
    }

    fn update_schedule_after_goal(&mut self, now_ms: u64) {
        if self.total_ml() >= self.goal_ml {
            self.next_reminder_at_ms = None;
        } else if self.reminders_enabled {
            self.schedule_after(now_ms, self.reminder_interval_minutes);
        }
    }

    fn schedule_after(&mut self, now_ms: u64, minutes: u16) {
        self.next_reminder_at_ms = Some(now_ms.saturating_add(u64::from(minutes) * 60_000));
    }

    fn sanitize(&mut self) {
        self.schema_version = SCHEMA_VERSION;
        self.goal_ml = self.goal_ml.clamp(MIN_GOAL_ML, MAX_GOAL_ML);
        if !REMINDER_INTERVALS.contains(&self.reminder_interval_minutes) {
            self.reminder_interval_minutes = 60;
        }
        self.entries.retain(|entry| {
            (25..=MAX_ENTRY_ML).contains(&entry.amount_ml)
                && !entry.time.chars().any(char::is_control)
                && entry.time.len() <= 16
        });
        if self.entries.len() > MAX_ENTRIES {
            self.entries.drain(..self.entries.len() - MAX_ENTRIES);
        }
        if self.day.len() > 10 || self.day.chars().any(char::is_control) {
            self.day.clear();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TickResult {
    pub day_changed: bool,
    pub reminder_due: bool,
}
