//! Lightweight, local-only data for the dashboard home surface.
//!
//! This module deliberately does not own a timer, network client, or provider.
//! It samples the local clock, account name, and OS uptime when the UI asks for
//! a refresh. The UI can therefore update on a coarse cadence without keeping a
//! high-frequency render loop alive.

use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeSnapshot {
    pub greeting: String,
    pub identity: String,
    pub clock: String,
    pub date: String,
    pub uptime: String,
    pub attention: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalClock {
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
}

impl HomeSnapshot {
    pub fn sample(telemetry_status: &str, started: Instant) -> Self {
        let clock = local_clock();
        let username = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let uptime = system_uptime().unwrap_or_else(|| started.elapsed());
        let attention = if telemetry_status.contains("fresh") {
            "All local telemetry is current".to_string()
        } else if telemetry_status.contains("waiting") {
            "Waiting for the first live telemetry sample".to_string()
        } else {
            format!("Telemetry: {telemetry_status}")
        };

        Self {
            greeting: greeting(clock.hour, &username),
            identity: format!("Signed in locally as {username}"),
            clock: format!("{:02}:{:02}", clock.hour, clock.minute),
            date: format_date(clock),
            uptime: format!("System uptime {}", format_duration(uptime)),
            attention,
        }
    }
}

/// Local calendar date in a stable key format for daily app features.
pub fn local_day_key() -> String {
    let clock = local_clock();
    format!("{:04}-{:02}-{:02}", clock.year, clock.month, clock.day)
}

/// Local wall-clock time suitable for short activity labels.
pub fn local_time_label() -> String {
    let clock = local_clock();
    format!("{:02}:{:02}", clock.hour, clock.minute)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarCell {
    pub label: String,
    pub current_month: bool,
    pub today: bool,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalendarModel {
    today_year: i32,
    today_month: u8,
    today_day: u8,
    selected_year: i32,
    selected_month: u8,
    selected_day: u8,
    view_year: i32,
    view_month: u8,
}

impl Default for CalendarModel {
    fn default() -> Self {
        Self::new()
    }
}

impl CalendarModel {
    pub fn new() -> Self {
        let clock = local_clock();
        Self::for_date(clock.year as i32, clock.month as u8, clock.day as u8)
    }

    pub fn for_date(year: i32, month: u8, day: u8) -> Self {
        let month = month.clamp(1, 12);
        let day = day.clamp(1, month_days(year, month));
        Self {
            today_year: year,
            today_month: month,
            today_day: day,
            selected_year: year,
            selected_month: month,
            selected_day: day,
            view_year: year,
            view_month: month,
        }
    }

    pub fn title(&self) -> String {
        format!("{} {}", month_name(self.view_month), self.view_year)
    }

    pub fn selected_label(&self) -> String {
        let prefix = if self.selected_year == self.today_year
            && self.selected_month == self.today_month
            && self.selected_day == self.today_day
        {
            "Today"
        } else {
            "Selected"
        };
        let weekday = weekday_name(weekday(
            self.selected_year,
            self.selected_month,
            self.selected_day,
        ));
        format!(
            "{prefix} · {weekday}, {} {:02}, {}",
            month_name(self.selected_month),
            self.selected_day,
            self.selected_year
        )
    }

    /// Build six stable calendar weeks, including muted adjacent-month dates.
    pub fn day_cells(&self) -> Vec<CalendarCell> {
        (0..42)
            .filter_map(|index| {
                self.cell_date(index)
                    .map(|(year, month, day, current_month)| CalendarCell {
                        label: format!("{day:02}"),
                        current_month,
                        today: year == self.today_year
                            && month == self.today_month
                            && day == self.today_day,
                        selected: year == self.selected_year
                            && month == self.selected_month
                            && day == self.selected_day,
                    })
            })
            .collect()
    }

    /// Keep a compact text form for diagnostics and existing snapshots.
    pub fn grid_text(&self) -> String {
        let cells = self.day_cells();
        let mut lines = vec![" Mo   Tu   We   Th   Fr   Sa   Su ".to_string()];
        for week in cells.chunks(7) {
            lines.push(
                week.iter()
                    .map(|cell| {
                        if cell.selected {
                            format!("[{}]", cell.label)
                        } else {
                            format!(" {} ", cell.label)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        lines.join("\n")
    }

    pub fn select_day(&mut self, index: usize) {
        if let Some((year, month, day, _)) = self.cell_date(index) {
            self.selected_year = year;
            self.selected_month = month;
            self.selected_day = day;
            self.view_year = year;
            self.view_month = month;
        }
    }

    fn cell_date(&self, index: usize) -> Option<(i32, u8, u8, bool)> {
        if index >= 42 {
            return None;
        }

        let leading = weekday(self.view_year, self.view_month, 1) as i32;
        let total = i32::from(month_days(self.view_year, self.view_month));
        let offset = index as i32 - leading + 1;

        if offset < 1 {
            let (year, month) = if self.view_month == 1 {
                (self.view_year - 1, 12)
            } else {
                (self.view_year, self.view_month - 1)
            };
            let day = i32::from(month_days(year, month)) + offset;
            Some((year, month, day as u8, false))
        } else if offset > total {
            let (year, month) = if self.view_month == 12 {
                (self.view_year + 1, 1)
            } else {
                (self.view_year, self.view_month + 1)
            };
            Some((year, month, (offset - total) as u8, false))
        } else {
            Some((self.view_year, self.view_month, offset as u8, true))
        }
    }

    pub fn shift_month(&mut self, delta: i32) {
        let absolute = self.view_year.saturating_mul(12)
            + i32::from(self.view_month.saturating_sub(1))
            + delta;
        self.view_year = absolute.div_euclid(12);
        self.view_month = (absolute.rem_euclid(12) + 1) as u8;
    }

    pub fn reset(&mut self) {
        self.view_year = self.today_year;
        self.view_month = self.today_month;
        self.selected_year = self.today_year;
        self.selected_month = self.today_month;
        self.selected_day = self.today_day;
    }
}

fn month_name(month: u8) -> &'static str {
    [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ]
    .get(month.saturating_sub(1) as usize)
    .copied()
    .unwrap_or("Unknown month")
}

fn weekday_name(index: usize) -> &'static str {
    ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]
        .get(index)
        .copied()
        .unwrap_or("Unknown day")
}

fn is_leap_year(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn month_days(year: i32, month: u8) -> u8 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn weekday(year: i32, month: u8, day: u8) -> usize {
    // 1970-01-01 was Thursday; Monday is index zero.
    (days_from_civil(year, month as u32, day as u32) + 3).rem_euclid(7) as usize
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn greeting(hour: u16, username: &str) -> String {
    let period = match hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    };
    format!("{period}, {username}")
}

fn format_date(clock: LocalClock) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let month = MONTHS
        .get(clock.month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("Unknown month");
    format!("{month} {}, {}", clock.day, clock.year)
}

fn format_duration(duration: Duration) -> String {
    let total_minutes = duration.as_secs() / 60;
    let days = total_minutes / (24 * 60);
    let hours = (total_minutes / 60) % 24;
    let minutes = total_minutes % 60;
    if days > 0 {
        format!("{days}d {hours:02}h {minutes:02}m")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else {
        format!("{minutes}m")
    }
}

#[cfg(all(windows, feature = "home-platform"))]
fn local_clock() -> LocalClock {
    use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

    let mut value = SYSTEMTIME::default();
    // SAFETY: GetLocalTime writes exactly one SYSTEMTIME to the valid pointer.
    unsafe { GetLocalTime(&mut value) };
    LocalClock {
        year: value.wYear,
        month: value.wMonth,
        day: value.wDay,
        hour: value.wHour,
        minute: value.wMinute,
    }
}

#[cfg(not(all(windows, feature = "home-platform")))]
fn local_clock() -> LocalClock {
    // Non-Windows builds are useful for state tests. Keep their fallback
    // deterministic enough for the UI contract without adding a date crate.
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = seconds / 86_400;
    let hour = ((seconds / 3_600) % 24) as u16;
    let minute = ((seconds / 60) % 60) as u16;
    let (year, month, day) = civil_from_days(days as i64);
    LocalClock {
        year,
        month,
        day,
        hour,
        minute,
    }
}

#[cfg(all(windows, feature = "home-platform"))]
fn system_uptime() -> Option<Duration> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    // SAFETY: GetTickCount64 has no arguments and is available on supported
    // Windows versions.
    Some(Duration::from_millis(unsafe { GetTickCount64() }))
}

#[cfg(not(all(windows, feature = "home-platform")))]
fn system_uptime() -> Option<Duration> {
    None
}

#[cfg(not(all(windows, feature = "home-platform")))]
fn civil_from_days(days: i64) -> (u16, u16, u16) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year as u16, month as u16, day as u16)
}

#[cfg(test)]
mod tests {
    use super::{CalendarModel, LocalClock, format_date, format_duration, greeting};
    use std::time::Duration;

    #[test]
    fn greeting_tracks_local_period() {
        assert_eq!(greeting(6, "Ada"), "Good morning, Ada");
        assert_eq!(greeting(13, "Ada"), "Good afternoon, Ada");
        assert_eq!(greeting(22, "Ada"), "Good evening, Ada");
    }

    #[test]
    fn date_and_uptime_are_compact_and_readable() {
        assert_eq!(
            format_date(LocalClock {
                year: 2026,
                month: 11,
                day: 16,
                hour: 17,
                minute: 30,
            }),
            "November 16, 2026"
        );
        assert_eq!(format_duration(Duration::from_secs(90)), "1m");
        assert_eq!(format_duration(Duration::from_secs(3_661)), "1h 01m");
        assert_eq!(format_duration(Duration::from_secs(90_061)), "1d 01h 01m");
    }

    #[test]
    fn calendar_handles_leap_months_and_navigation() {
        let mut calendar = CalendarModel::for_date(2024, 2, 29);
        assert!(calendar.title().starts_with("February 2024"));
        assert!(calendar.grid_text().contains("[29]"));
        calendar.shift_month(1);
        assert!(calendar.title().starts_with("March 2024"));
        calendar.shift_month(-2);
        assert!(calendar.title().starts_with("January 2024"));
        calendar.reset();
        assert!(calendar.title().starts_with("February 2024"));
    }
}
