//! Process-wide logging: non-blocking channel, one writer thread, one file per day.
//!
//! Callers only format and enqueue, so no file I/O happens on the UI thread. The writer
//! thread owns the file, flushes every line so a crash cannot lose the tail, and reopens
//! the file when the local date changes.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
};

#[cfg(not(all(
    windows,
    any(
        feature = "home-platform",
        feature = "telemetry-platform",
        feature = "window-platform"
    )
)))]
use std::time::{SystemTime, UNIX_EPOCH};

/// Severity of a record. Ordered so a threshold check is one comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
        }
    }

    fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "error" => Level::Error,
            "warn" | "warning" => Level::Warn,
            "debug" => Level::Debug,
            _ => Level::Info,
        }
    }
}

/// A formatted record. The caller stamps the time so it matches the call site.
struct LogRecord {
    level: Level,
    target: &'static str,
    message: String,
    /// Local `YYYY-MM-DDTHH:MM:SS.mmm`; its first ten characters are the daily file name.
    at: String,
}

static SENDER: OnceLock<SyncSender<LogRecord>> = OnceLock::new();
static MAX_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static DROPPED: AtomicU64 = AtomicU64::new(0);

const CHANNEL_CAPACITY: usize = 256;

/// Start the writer thread and install the panic hook. Idempotent.
///
/// Logging still works if the log directory cannot be created: records go to stderr only,
/// so a startup failure stays visible from a console launch.
pub fn init() {
    init_at(Level::from_name(
        std::env::var("DARKBOARD_LOG_LEVEL")
            .as_deref()
            .unwrap_or("info"),
    ));
}

fn init_at(level: Level) {
    MAX_LEVEL.store(level as u8, Ordering::Relaxed);
    let (sender, receiver) = mpsc::sync_channel(CHANNEL_CAPACITY);
    if SENDER.set(sender).is_err() {
        return;
    }
    spawn_writer(receiver);
    install_panic_hook();
}

/// `YYYY-MM-DDTHH:MM:SS.mmm` in local time, milliseconds included.
///
/// Windows reads the local clock through `GetLocalTime`; every other platform falls back
/// to a UTC timestamp derived from the Unix epoch.
fn local_timestamp() -> String {
    #[cfg(all(
        windows,
        any(
            feature = "home-platform",
            feature = "telemetry-platform",
            feature = "window-platform"
        )
    ))]
    {
        use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};
        let mut now = SYSTEMTIME::default();
        unsafe { GetLocalTime(&mut now) };
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
            now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
        )
    }
    #[cfg(not(all(
        windows,
        any(
            feature = "home-platform",
            feature = "telemetry-platform",
            feature = "window-platform"
        )
    )))]
    {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000",
            seconds / 3_600 % 24,
            seconds / 60 % 60,
            seconds % 60
        )
    }
}

/// Civil date from days since the Unix epoch.
#[cfg(not(all(
    windows,
    any(
        feature = "home-platform",
        feature = "telemetry-platform",
        feature = "window-platform"
    )
)))]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 1_460_96 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = day_of_year + (year_of_era / 100 - year_of_era / 400 + 511);
    let month = (shifted / 153 + 1) as u32;
    let day = (shifted % 153 + 11) % 153 + 1;
    (if month <= 2 { year + 1 } else { year }, month, day as u32)
}

/// `%LOCALAPPDATA%\Darkboard\logs`, beside `settings.json`.
fn log_dir() -> PathBuf {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    root.join("Darkboard").join("logs")
}

fn log_path_for_date(dir: &Path, date: &str) -> PathBuf {
    dir.join(format!("darkboard-{date}.log"))
}

/// Delete `darkboard-YYYY-MM-DD.log` files that are not from `keep_date`.
fn prune_old_logs(dir: &Path, keep_date: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let dated = name.starts_with("darkboard-")
            && name.len() == "darkboard-0000-00-00.log".len()
            && name.ends_with(".log");
        if dated && !name.contains(keep_date) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The single writer: owns the file, flushes each line, rolls over on a new date.
fn spawn_writer(receiver: mpsc::Receiver<LogRecord>) {
    thread::spawn(move || {
        let dir = log_dir();
        let _ = fs::create_dir_all(&dir);
        prune_old_logs(&dir, &local_timestamp()[..10]);

        let mut file: Option<fs::File> = None;
        let mut file_date = String::new();

        for record in receiver {
            let date = record.at[..10].to_string();
            if date != file_date {
                match OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_path_for_date(&dir, &date))
                {
                    Ok(handle) => {
                        file = Some(handle);
                        file_date = date;
                    }
                    Err(error) => {
                        // A missing log directory must not stop the app.
                        let _ = writeln!(io::stderr(), "log open failed for {date}: {error}");
                    }
                }
            }

            let dropped = DROPPED.swap(0, Ordering::Relaxed);
            let prefix = if dropped > 0 {
                format!("(+{dropped} dropped) ")
            } else {
                String::new()
            };
            let line = format!(
                "{}{} {} {}: {}\n",
                prefix,
                record.at,
                record.level.as_str(),
                record.target,
                record.message.replace('\n', "\n    ")
            );

            // Flush every line so the tail survives an abrupt exit.
            if let Some(file) = file.as_mut() {
                let _ = file.write_all(line.as_bytes());
                let _ = file.flush();
            }
            let _ = io::stderr().write_all(line.as_bytes());
        }
    });
}

/// Enqueue a record if its level is enabled. Formatting is on the caller; I/O is not.
pub fn log(level: Level, target: &'static str, args: std::fmt::Arguments<'_>) {
    if (level as u8) > MAX_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let record = LogRecord {
        level,
        target,
        message: args.to_string(),
        at: local_timestamp(),
    };
    match SENDER.get() {
        Some(sender) => {
            if let Err(TrySendError::Full(_)) = sender.try_send(record) {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        // Before init() the channel does not exist, so write straight to stderr.
        None => {
            let _ = writeln!(
                io::stderr(),
                "{} {} {}: {}",
                record.at,
                record.level.as_str(),
                record.target,
                record.message
            );
        }
    }
}

fn install_panic_hook() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        std::panic::set_hook(Box::new(|info| {
            let location = info
                .location()
                .map(|location| format!("{}:{}", location.file(), location.line()))
                .unwrap_or_else(|| "unknown location".to_string());
            // force_capture so frames are present even without RUST_BACKTRACE.
            let backtrace = std::backtrace::Backtrace::force_capture();
            log(
                Level::Error,
                "panic",
                format_args!("{info}\n  at {location}\n  backtrace:\n{backtrace}"),
            );
        }));
    });
}

#[macro_export]
macro_rules! log_at {
    ($level:expr, $($arg:tt)*) => {
        $crate::app_log::log($level, module_path!(), format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log_at!($crate::app_log::Level::Error, $($arg)*) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log_at!($crate::app_log::Level::Warn, $($arg)*) };
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log_at!($crate::app_log::Level::Info, $($arg)*) };
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::log_at!($crate::app_log::Level::Debug, $($arg)*) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_ordering_is_error_to_debug() {
        assert!(Level::Error < Level::Warn);
        assert!(Level::Warn < Level::Info);
        assert!(Level::Info < Level::Debug);
    }

    #[test]
    fn level_names_parse_case_insensitively() {
        assert_eq!(Level::from_name("ERROR"), Level::Error);
        assert_eq!(Level::from_name(" Warning "), Level::Warn);
        assert_eq!(Level::from_name("debug"), Level::Debug);
        assert_eq!(Level::from_name("anything"), Level::Info);
    }

    #[test]
    fn timestamp_carries_millisecond_precision() {
        let stamp = local_timestamp();
        assert_eq!(stamp.len(), "2026-01-02T03:04:05.678".len());
        assert_eq!(&stamp[10..11], "T");
    }

    #[test]
    fn daily_path_carries_the_date() {
        let path = log_path_for_date(Path::new("/tmp"), "2026-01-02");
        assert!(path.to_string_lossy().ends_with("darkboard-2026-01-02.log"));
    }

    #[test]
    fn panic_hook_writes_message_location_and_backtrace() {
        let dir = std::env::temp_dir().join(format!("darkboard-panic-test-{}", std::process::id()));
        // Rust runs the tests of a binary on one thread by default, so this is race-free.
        unsafe { std::env::set_var("LOCALAPPDATA", &dir) };
        init_at(Level::Info);

        let result = std::panic::catch_unwind(|| panic!("boom from test"));
        assert!(result.is_err());
        // The writer thread flushes each line; give it a moment to drain the channel.
        std::thread::sleep(std::time::Duration::from_millis(200));

        // The writer owns the path: LOCALAPPDATA/Darkboard/logs/darkboard-<date>.log.
        let log = fs::read_to_string(log_path_for_date(&log_dir(), &local_timestamp()[..10]))
            .expect("panic should reach the daily log");
        assert!(log.contains("boom from test"), "{log}");
        assert!(log.contains("app_log.rs"), "location missing: {log}");
        assert!(log.contains("backtrace"), "backtrace missing: {log}");
        assert!(log.contains("panicked at"), "panic header missing: {log}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_keeps_only_todays_file() {
        let dir = std::env::temp_dir().join(format!("darkboard-log-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        for date in ["2026-01-01", "2026-01-02", "2026-01-03"] {
            let _ = fs::write(log_path_for_date(&dir, date), "line\n");
        }
        prune_old_logs(&dir, "2026-01-03");
        assert!(!log_path_for_date(&dir, "2026-01-01").exists());
        assert!(!log_path_for_date(&dir, "2026-01-02").exists());
        assert!(log_path_for_date(&dir, "2026-01-03").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn civil_date_conversion_matches_the_epoch() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(59), (1970, 3, 1));
        assert_eq!(civil_from_days(20_089), (2025, 1, 1));
    }
}
