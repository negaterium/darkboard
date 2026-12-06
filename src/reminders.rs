//! Local, persistent one-shot reminders for the dashboard dock.

use serde::{Deserialize, Serialize};
use std::{io, path::{Path, PathBuf}};

const SCHEMA_VERSION: u32 = 1;
pub const MAX_REMINDERS: usize = 200;
pub const MAX_TITLE_CHARS: usize = 160;
pub const SNOOZE_MINUTES: u16 = 10;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReminderEntry {
    pub title: String,
    pub due_date: String,
    pub due_time: String,
    pub completed: bool,
    #[serde(default)]
    pub notified: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct ReminderStore {
    schema_version: u32,
    sound_enabled: bool,
    reminders: Vec<ReminderEntry>,
}

impl Default for ReminderStore {
    fn default() -> Self {
        Self { schema_version: SCHEMA_VERSION, sound_enabled: true, reminders: Vec::new() }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddError { EmptyTitle, TitleTooLong, InvalidDate, InvalidTime, InThePast, Full }

impl AddError {
    pub const fn message(self) -> &'static str {
        match self {
            Self::EmptyTitle => "Enter a reminder title",
            Self::TitleTooLong => "Reminder titles are limited to 160 characters",
            Self::InvalidDate => "Use a real date in YYYY-MM-DD format",
            Self::InvalidTime => "Use a time in 24-hour HH:MM format",
            Self::InThePast => "Choose a future date and time",
            Self::Full => "The reminder list is full; remove one first",
        }
    }
}

impl ReminderStore {
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut store: Self = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid reminders: {error}"))
        })?;
        if store.schema_version > SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("reminder schema {} is newer than {SCHEMA_VERSION}", store.schema_version),
            ));
        }
        store.sanitize();
        Ok(store)
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        crate::settings::write_json_atomic(path, self)
    }

    pub fn path() -> PathBuf {
        crate::settings::settings_path().with_file_name("dashboard-reminders.json")
    }

    pub fn items(&self) -> &[ReminderEntry] { &self.reminders }
    pub fn sound_enabled(&self) -> bool { self.sound_enabled }
    pub fn toggle_sound(&mut self) { self.sound_enabled = !self.sound_enabled; }

    pub fn counts(&self, today: &str, now: &str) -> (usize, usize, usize) {
        let mut due = 0;
        let mut upcoming = 0;
        let mut completed = 0;
        for reminder in &self.reminders {
            if reminder.completed {
                completed += 1;
            } else if is_due(reminder, today, now) {
                due += 1;
            } else {
                upcoming += 1;
            }
        }
        (due, upcoming, completed)
    }

    pub fn add(
        &mut self,
        title: &str,
        due_date: &str,
        due_time: &str,
        today: &str,
        now: &str,
    ) -> Result<(), AddError> {
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) { return Err(AddError::EmptyTitle); }
        if title.chars().count() > MAX_TITLE_CHARS { return Err(AddError::TitleTooLong); }
        if !valid_date(due_date) { return Err(AddError::InvalidDate); }
        if !valid_time(due_time) { return Err(AddError::InvalidTime); }
        if !valid_date(today) || !valid_time(now) || (due_date, due_time) <= (today, now) {
            return Err(AddError::InThePast);
        }
        if self.reminders.len() >= MAX_REMINDERS { return Err(AddError::Full); }
        self.reminders.push(ReminderEntry {
            title: title.to_string(),
            due_date: due_date.to_string(),
            due_time: due_time.to_string(),
            completed: false,
            notified: false,
        });
        self.sort_items();
        Ok(())
    }

    pub fn update(
        &mut self,
        index: usize,
        title: &str,
        due_date: &str,
        due_time: &str,
        today: &str,
        now: &str,
    ) -> Result<(), AddError> {
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) { return Err(AddError::EmptyTitle); }
        if title.chars().count() > MAX_TITLE_CHARS { return Err(AddError::TitleTooLong); }
        if !valid_date(due_date) { return Err(AddError::InvalidDate); }
        if !valid_time(due_time) { return Err(AddError::InvalidTime); }
        if !valid_date(today) || !valid_time(now) || (due_date, due_time) <= (today, now) {
            return Err(AddError::InThePast);
        }
        let Some(reminder) = self.reminders.get_mut(index) else { return Err(AddError::InThePast); };
        if reminder.completed { return Err(AddError::InThePast); }
        reminder.title = title.to_string();
        reminder.due_date = due_date.to_string();
        reminder.due_time = due_time.to_string();
        reminder.notified = false;
        self.sort_items();
        Ok(())
    }

    pub fn complete(&mut self, index: usize) -> bool {
        let Some(reminder) = self.reminders.get_mut(index) else { return false; };
        reminder.completed = true;
        self.sort_items();
        true
    }

    pub fn delete(&mut self, index: usize) -> bool {
        if index >= self.reminders.len() { return false; }
        self.reminders.remove(index);
        true
    }

    pub fn clear_completed(&mut self) -> usize {
        let before = self.reminders.len();
        self.reminders.retain(|item| !item.completed);
        before - self.reminders.len()
    }

    pub fn snooze(&mut self, index: usize, today: &str, now: &str) -> bool {
        let Some(reminder) = self.reminders.get_mut(index) else { return false; };
        if reminder.completed || !valid_date(today) || !valid_time(now) { return false; }
        let Some((date, time)) = add_minutes(today, now, SNOOZE_MINUTES) else { return false; };
        reminder.due_date = date;
        reminder.due_time = time;
        reminder.notified = false;
        self.sort_items();
        true
    }

    /// Marks newly due reminders once so an alert is emitted only on the due transition.
    pub fn tick(&mut self, today: &str, now: &str) -> bool {
        let mut newly_due = false;
        for reminder in &mut self.reminders {
            if !reminder.completed && !reminder.notified && is_due(reminder, today, now) {
                reminder.notified = true;
                newly_due = true;
            }
        }
        newly_due
    }

    pub fn reminder_when(reminder: &ReminderEntry, today: &str, now: &str) -> String {
        if is_due(reminder, today, now) { return "Due now".to_string(); }
        if reminder.due_date == today { return format!("Today · {}", reminder.due_time); }
        if next_day(today).as_deref() == Some(reminder.due_date.as_str()) {
            return format!("Tomorrow · {}", reminder.due_time);
        }
        format!("{} · {}", reminder.due_date, reminder.due_time)
    }

    fn sort_items(&mut self) {
        self.reminders.sort_by(|a, b| {
            a.completed.cmp(&b.completed)
                .then_with(|| a.due_date.cmp(&b.due_date))
                .then_with(|| a.due_time.cmp(&b.due_time))
        });
    }

    fn sanitize(&mut self) {
        self.schema_version = SCHEMA_VERSION;
        self.reminders.retain(|item| {
            !item.title.trim().is_empty()
                && !item.title.chars().any(char::is_control)
                && item.title.chars().count() <= MAX_TITLE_CHARS
                && valid_date(&item.due_date)
                && valid_time(&item.due_time)
        });
        self.reminders.truncate(MAX_REMINDERS);
        self.sort_items();
    }
}

fn is_due(reminder: &ReminderEntry, today: &str, now: &str) -> bool {
    !reminder.completed && (reminder.due_date.as_str(), reminder.due_time.as_str()) <= (today, now)
}

fn valid_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' { return false; }
    let Ok(year) = value[0..4].parse::<u16>() else { return false; };
    let Ok(month) = value[5..7].parse::<u8>() else { return false; };
    let Ok(day) = value[8..10].parse::<u8>() else { return false; };
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) { return false; }
    let days = match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    (1..=days).contains(&day)
}

fn is_leap_year(year: u16) -> bool { year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) }

fn valid_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' { return false; }
    let Ok(hour) = value[0..2].parse::<u8>() else { return false; };
    let Ok(minute) = value[3..5].parse::<u8>() else { return false; };
    hour < 24 && minute < 60
}

pub fn suggested_due(today: &str, now: &str, minutes: u16) -> (String, String) {
    add_minutes(today, now, minutes).unwrap_or_else(|| (today.to_string(), now.to_string()))
}

fn add_minutes(date: &str, time: &str, delta: u16) -> Option<(String, String)> {
    if !valid_date(date) || !valid_time(time) { return None; }
    let hour = time[0..2].parse::<u16>().ok()?;
    let minute = time[3..5].parse::<u16>().ok()?;
    let total = hour * 60 + minute + delta;
    let next_date = if total >= 1440 { next_day(date)? } else { date.to_string() };
    let normalized = total % 1440;
    Some((next_date, format!("{:02}:{:02}", normalized / 60, normalized % 60)))
}

fn next_day(date: &str) -> Option<String> {
    if !valid_date(date) { return None; }
    let year = date[0..4].parse::<u16>().ok()?;
    let month = date[5..7].parse::<u8>().ok()?;
    let day = date[8..10].parse::<u8>().ok()?;
    let days = match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day < days { return Some(format!("{year:04}-{month:02}-{:02}", day + 1)); }
    if month < 12 { return Some(format!("{year:04}-{:02}-01", month + 1)); }
    (year < 9999).then(|| format!("{:04}-01-01", year + 1))
}
