//! Click-triggered, read-only lookup of an exact YouTube title in local
//! browser history. The resolver reads only URLs whose exact browser title
//! and visit time match the selected Darkboard history item.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::{
    collections::BTreeSet,
    ffi::{CStr, CString, OsStr, c_char, c_int, c_void},
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, SystemTime},
};

use windows_sys::{
    Win32::{
        Foundation::{FARPROC, FreeLibrary, HMODULE},
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::{PCSTR, PCWSTR},
};

use crate::media::{MediaHistoryItem, youtube_video_id_from_url};

const RECENT_WINDOW_MS: i64 = 3 * 60 * 60 * 1_000;
const CHROMIUM_EPOCH_OFFSET_MS: i64 = 11_644_473_600_000;
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
static NEXT_TEMP_DIRECTORY: AtomicU64 = AtomicU64::new(0);

type DatabaseHandle = c_void;
type StatementHandle = c_void;
type OpenV2 =
    unsafe extern "C" fn(*const c_char, *mut *mut DatabaseHandle, c_int, *const c_char) -> c_int;
type Close = unsafe extern "C" fn(*mut DatabaseHandle) -> c_int;
type PrepareV2 = unsafe extern "C" fn(
    *mut DatabaseHandle,
    *const c_char,
    c_int,
    *mut *mut StatementHandle,
    *mut *const c_char,
) -> c_int;
type BindText = unsafe extern "C" fn(
    *mut StatementHandle,
    c_int,
    *const c_char,
    c_int,
    Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int;
type BindInt64 = unsafe extern "C" fn(*mut StatementHandle, c_int, i64) -> c_int;
type Step = unsafe extern "C" fn(*mut StatementHandle) -> c_int;
type ColumnText = unsafe extern "C" fn(*mut StatementHandle, c_int) -> *const u8;
type Finalize = unsafe extern "C" fn(*mut StatementHandle) -> c_int;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Resolution {
    Found(String),
    NoMatch,
    Ambiguous,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupError {
    UnsupportedSource,
    NoBrowserProfiles,
    BrowserHistoryUnreadable,
    SystemSqliteUnavailable,
}

#[derive(Clone, Copy)]
enum Browser {
    Brave,
    Chrome,
    Edge,
    Firefox,
    Vivaldi,
    Opera,
    OperaGx,
}

fn browser_from_app_id(app_id: &str) -> Option<Browser> {
    let tokens = app_id
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<BTreeSet<_>>();
    if tokens.contains("brave") {
        Some(Browser::Brave)
    } else if tokens.contains("vivaldi") {
        Some(Browser::Vivaldi)
    } else if tokens.contains("firefox") {
        Some(Browser::Firefox)
    } else if tokens.contains("opera") && tokens.contains("gx") {
        Some(Browser::OperaGx)
    } else if tokens.contains("opera") {
        Some(Browser::Opera)
    } else if tokens.contains("edge")
        || tokens.contains("msedge")
        || tokens.contains("microsoftedge")
    {
        Some(Browser::Edge)
    } else if tokens.contains("chrome") {
        Some(Browser::Chrome)
    } else {
        None
    }
}

pub fn supports_source_app_id(app_id: &str) -> bool {
    browser_from_app_id(app_id).is_some()
}

struct SqliteApi {
    module: HMODULE,
    open_v2: OpenV2,
    close: Close,
    prepare_v2: PrepareV2,
    bind_text: BindText,
    bind_int64: BindInt64,
    step: Step,
    column_text: ColumnText,
    finalize: Finalize,
}

impl SqliteApi {
    fn load() -> Result<Self, LookupError> {
        let dll_name: Vec<u16> = OsStr::new("winsqlite3.dll")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let module = unsafe {
            LoadLibraryExW(
                dll_name.as_ptr() as PCWSTR,
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(LookupError::SystemSqliteUnavailable);
        }

        let loaded = (|| unsafe {
            Ok(Self {
                module,
                open_v2: load_symbol(module, b"sqlite3_open_v2\0")?,
                close: load_symbol(module, b"sqlite3_close\0")?,
                prepare_v2: load_symbol(module, b"sqlite3_prepare_v2\0")?,
                bind_text: load_symbol(module, b"sqlite3_bind_text\0")?,
                bind_int64: load_symbol(module, b"sqlite3_bind_int64\0")?,
                step: load_symbol(module, b"sqlite3_step\0")?,
                column_text: load_symbol(module, b"sqlite3_column_text\0")?,
                finalize: load_symbol(module, b"sqlite3_finalize\0")?,
            })
        })();
        if loaded.is_err() {
            unsafe { FreeLibrary(module) };
        }
        loaded
    }
}

impl Drop for SqliteApi {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.module) };
    }
}

unsafe fn load_symbol<T: Copy>(module: HMODULE, name: &'static [u8]) -> Result<T, LookupError> {
    let procedure: FARPROC = unsafe { GetProcAddress(module, name.as_ptr() as PCSTR) };
    let Some(procedure) = procedure else {
        return Err(LookupError::SystemSqliteUnavailable);
    };
    if std::mem::size_of::<T>() != std::mem::size_of_val(&procedure) {
        return Err(LookupError::SystemSqliteUnavailable);
    }
    Ok(unsafe { std::mem::transmute_copy(&procedure) })
}

struct Database<'a> {
    api: &'a SqliteApi,
    handle: *mut DatabaseHandle,
}

impl Drop for Database<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.close)(self.handle) };
    }
}

struct Statement<'a> {
    api: &'a SqliteApi,
    handle: *mut StatementHandle,
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { (self.api.finalize)(self.handle) };
    }
}

/// Look up a YouTube URL from the installed local browser profiles. This is
/// intended to run on a worker thread and is called only after a history row
/// is clicked. A result is returned only when all readable profiles yield one
/// distinct video ID.
pub fn resolve_youtube_video_id(item: &MediaHistoryItem) -> Result<Resolution, LookupError> {
    let browser = browser_from_app_id(&item.app_id).ok_or(LookupError::UnsupportedSource)?;
    let title_variants = exact_title_variants(&item.title);
    if title_variants.is_empty() || item.last_seen_ms == 0 {
        return Ok(Resolution::NoMatch);
    }

    let profiles = discover_history_databases(browser)?;
    if profiles.is_empty() {
        return Err(LookupError::NoBrowserProfiles);
    }

    let api = SqliteApi::load()?;
    let (chromium_start, chromium_end, firefox_start, firefox_end) = time_bounds(item.last_seen_ms);
    let mut video_ids = BTreeSet::new();
    for profile in profiles {
        let ids = query_profile_safely(
            &api,
            &profile.path,
            profile.dialect,
            &title_variants,
            chromium_start,
            chromium_end,
            firefox_start,
            firefox_end,
        )?;
        video_ids.extend(ids);
        if video_ids.len() > 1 {
            return Ok(Resolution::Ambiguous);
        }
    }

    Ok(match video_ids.into_iter().next() {
        Some(video_id) => Resolution::Found(video_id),
        None => Resolution::NoMatch,
    })
}

fn exact_title_variants(title: &str) -> Vec<String> {
    let title = title.trim();
    if title.is_empty() || title.len() > 1_024 {
        return Vec::new();
    }
    let mut values = BTreeSet::new();
    values.insert(title.to_string());
    values.insert(format!("{title} - YouTube"));
    values.insert(format!("{title} - YouTube Music"));
    values.into_iter().collect()
}

fn time_bounds(last_seen_ms: u64) -> (i64, i64, i64, i64) {
    let center = i64::try_from(last_seen_ms).unwrap_or(i64::MAX);
    let start_ms = center.saturating_sub(RECENT_WINDOW_MS).max(0);
    let end_ms = center.saturating_add(RECENT_WINDOW_MS);
    let firefox_start = start_ms.saturating_mul(1_000);
    let firefox_end = end_ms.saturating_mul(1_000);
    let chromium_start = start_ms
        .saturating_add(CHROMIUM_EPOCH_OFFSET_MS)
        .saturating_mul(1_000);
    let chromium_end = end_ms
        .saturating_add(CHROMIUM_EPOCH_OFFSET_MS)
        .saturating_mul(1_000);
    (chromium_start, chromium_end, firefox_start, firefox_end)
}

#[derive(Clone, Copy)]
enum Dialect {
    Chromium,
    Firefox,
}

struct HistoryDatabase {
    path: PathBuf,
    dialect: Dialect,
}

fn discover_history_databases(browser: Browser) -> Result<Vec<HistoryDatabase>, LookupError> {
    let mut databases = Vec::new();
    match browser {
        Browser::Brave | Browser::Chrome | Browser::Edge | Browser::Vivaldi => {
            if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                let relative = match browser {
                    Browser::Brave => "BraveSoftware\\Brave-Browser\\User Data",
                    Browser::Chrome => "Google\\Chrome\\User Data",
                    Browser::Edge => "Microsoft\\Edge\\User Data",
                    Browser::Vivaldi => "Vivaldi\\User Data",
                    _ => unreachable!(),
                };
                add_profile_databases(
                    &local.join(relative),
                    "History",
                    Dialect::Chromium,
                    &mut databases,
                )?;
            }
        }
        Browser::Firefox => {
            if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                add_profile_databases(
                    &local.join("Mozilla\\Firefox\\Profiles"),
                    "places.sqlite",
                    Dialect::Firefox,
                    &mut databases,
                )?;
            }
            if let Some(roaming) = std::env::var_os("APPDATA").map(PathBuf::from) {
                add_profile_databases(
                    &roaming.join("Mozilla\\Firefox\\Profiles"),
                    "places.sqlite",
                    Dialect::Firefox,
                    &mut databases,
                )?;
            }
        }
        Browser::Opera | Browser::OperaGx => {
            if let Some(roaming) = std::env::var_os("APPDATA").map(PathBuf::from) {
                let opera = roaming.join("Opera Software");
                let profile_name = match browser {
                    Browser::Opera => "Opera Stable",
                    Browser::OperaGx => "Opera GX Stable",
                    _ => unreachable!(),
                };
                let profile = opera.join(profile_name);
                add_database_if_present(
                    profile.join("History"),
                    Dialect::Chromium,
                    &mut databases,
                )?;
                add_profile_databases(&profile, "History", Dialect::Chromium, &mut databases)?;
            }
        }
    }

    databases.sort_by(|left, right| left.path.cmp(&right.path));
    databases.dedup_by(|left, right| left.path == right.path);
    Ok(databases)
}

fn add_profile_databases(
    root: &Path,
    filename: &str,
    dialect: Dialect,
    databases: &mut Vec<HistoryDatabase>,
) -> Result<(), LookupError> {
    match fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(LookupError::BrowserHistoryUnreadable),
    }
    let entries = fs::read_dir(root).map_err(|_| LookupError::BrowserHistoryUnreadable)?;
    for entry in entries {
        let entry = entry.map_err(|_| LookupError::BrowserHistoryUnreadable)?;
        let is_directory = entry
            .file_type()
            .map_err(|_| LookupError::BrowserHistoryUnreadable)?
            .is_dir();
        if is_directory {
            add_database_if_present(entry.path().join(filename), dialect, databases)?;
        }
    }
    Ok(())
}

fn add_database_if_present(
    path: PathBuf,
    dialect: Dialect,
    databases: &mut Vec<HistoryDatabase>,
) -> Result<(), LookupError> {
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => databases.push(HistoryDatabase { path, dialect }),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(LookupError::BrowserHistoryUnreadable),
    }
    Ok(())
}

fn query_profile_safely(
    api: &SqliteApi,
    path: &Path,
    dialect: Dialect,
    titles: &[String],
    chromium_start: i64,
    chromium_end: i64,
    firefox_start: i64,
    firefox_end: i64,
) -> Result<BTreeSet<String>, LookupError> {
    if let Ok(ids) = query_database(
        api,
        path,
        dialect,
        titles,
        chromium_start,
        chromium_end,
        firefox_start,
        firefox_end,
    ) {
        return Ok(ids);
    }

    let snapshot = stable_snapshot(path)?;
    query_database(
        api,
        &snapshot.database_path,
        dialect,
        titles,
        chromium_start,
        chromium_end,
        firefox_start,
        firefox_end,
    )
    .map_err(|_| LookupError::BrowserHistoryUnreadable)
}

fn query_database(
    api: &SqliteApi,
    path: &Path,
    dialect: Dialect,
    titles: &[String],
    chromium_start: i64,
    chromium_end: i64,
    firefox_start: i64,
    firefox_end: i64,
) -> Result<BTreeSet<String>, ()> {
    if titles.len() != 3 {
        return Err(());
    }
    let filename = path.to_str().ok_or(())?;
    let filename = CString::new(filename).map_err(|_| ())?;
    let title_values = titles
        .iter()
        .map(|title| CString::new(title.as_str()).map_err(|_| ()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut raw_database = std::ptr::null_mut();
    let result = unsafe {
        (api.open_v2)(
            filename.as_ptr(),
            &mut raw_database,
            SQLITE_OPEN_READONLY,
            std::ptr::null(),
        )
    };
    if result != SQLITE_OK || raw_database.is_null() {
        if !raw_database.is_null() {
            unsafe { (api.close)(raw_database) };
        }
        return Err(());
    }
    let database = Database {
        api,
        handle: raw_database,
    };
    let (sql, start, end) = match dialect {
        Dialect::Chromium => (
            CHROMIUM_QUERY.as_ptr() as *const c_char,
            chromium_start,
            chromium_end,
        ),
        Dialect::Firefox => (
            FIREFOX_QUERY.as_ptr() as *const c_char,
            firefox_start,
            firefox_end,
        ),
    };
    let mut raw_statement = std::ptr::null_mut();
    let result = unsafe {
        (api.prepare_v2)(
            database.handle,
            sql,
            -1,
            &mut raw_statement,
            std::ptr::null_mut(),
        )
    };
    if result != SQLITE_OK || raw_statement.is_null() {
        if !raw_statement.is_null() {
            unsafe { (api.finalize)(raw_statement) };
        }
        return Err(());
    }
    let statement = Statement {
        api,
        handle: raw_statement,
    };
    for (index, title) in title_values.iter().enumerate() {
        if unsafe {
            (api.bind_text)(
                statement.handle,
                index as c_int + 1,
                title.as_ptr(),
                -1,
                None,
            )
        } != SQLITE_OK
        {
            return Err(());
        }
    }
    if unsafe { (api.bind_int64)(statement.handle, 4, start) } != SQLITE_OK
        || unsafe { (api.bind_int64)(statement.handle, 5, end) } != SQLITE_OK
    {
        return Err(());
    }

    let mut video_ids = BTreeSet::new();
    loop {
        match unsafe { (api.step)(statement.handle) } {
            SQLITE_ROW => {
                let raw_url = unsafe { (api.column_text)(statement.handle, 0) };
                if !raw_url.is_null() {
                    let url = unsafe { CStr::from_ptr(raw_url as *const c_char) }.to_string_lossy();
                    if let Some(video_id) = youtube_video_id_from_url(&url) {
                        video_ids.insert(video_id);
                        if video_ids.len() > 1 {
                            return Ok(video_ids);
                        }
                    }
                }
            }
            SQLITE_DONE => break,
            _ => return Err(()),
        }
    }
    Ok(video_ids)
}

const CHROMIUM_QUERY: &[u8] = b"SELECT urls.url FROM urls JOIN visits ON visits.url = urls.id WHERE urls.title IN (?1, ?2, ?3) AND visits.visit_time BETWEEN ?4 AND ?5 AND (urls.url LIKE 'https://youtube.com/%' OR urls.url LIKE 'https://www.youtube.com/%' OR urls.url LIKE 'https://m.youtube.com/%' OR urls.url LIKE 'https://music.youtube.com/%' OR urls.url LIKE 'https://youtu.be/%' OR urls.url LIKE 'https://www.youtu.be/%')\0";
const FIREFOX_QUERY: &[u8] = b"SELECT moz_places.url FROM moz_places JOIN moz_historyvisits ON moz_historyvisits.place_id = moz_places.id WHERE moz_places.title IN (?1, ?2, ?3) AND moz_historyvisits.visit_date BETWEEN ?4 AND ?5 AND (moz_places.url LIKE 'https://youtube.com/%' OR moz_places.url LIKE 'https://www.youtube.com/%' OR moz_places.url LIKE 'https://m.youtube.com/%' OR moz_places.url LIKE 'https://music.youtube.com/%' OR moz_places.url LIKE 'https://youtu.be/%' OR moz_places.url LIKE 'https://www.youtu.be/%')\0";

#[derive(Clone, Debug, Eq, PartialEq)]
struct FileStamp {
    length_before: u64,
    length_after: u64,
    read_length: u64,
    modified_before: Option<SystemTime>,
    modified_after: Option<SystemTime>,
    digest_a: u64,
    digest_b: u64,
}

fn file_stamp(path: &Path) -> Result<Option<FileStamp>, LookupError> {
    match fs::metadata(path) {
        Ok(before) => {
            if before.len() > MAX_SNAPSHOT_BYTES {
                return Err(LookupError::BrowserHistoryUnreadable);
            }
            let mut file =
                fs::File::open(path).map_err(|_| LookupError::BrowserHistoryUnreadable)?;
            let mut buffer = [0u8; 64 * 1024];
            let mut read_length = 0u64;
            let mut digest_a = 0xcbf29ce484222325u64;
            let mut digest_b = 0x9e3779b97f4a7c15u64;
            loop {
                let read = file
                    .read(&mut buffer)
                    .map_err(|_| LookupError::BrowserHistoryUnreadable)?;
                if read == 0 {
                    break;
                }
                read_length = read_length.saturating_add(read as u64);
                if read_length > MAX_SNAPSHOT_BYTES {
                    return Err(LookupError::BrowserHistoryUnreadable);
                }
                for byte in &buffer[..read] {
                    digest_a = (digest_a ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
                    digest_b = (digest_b ^ (u64::from(*byte) + 0x9e37))
                        .rotate_left(7)
                        .wrapping_mul(0x94d049bb133111eb);
                }
            }
            let after = fs::metadata(path).map_err(|_| LookupError::BrowserHistoryUnreadable)?;
            Ok(Some(FileStamp {
                length_before: before.len(),
                length_after: after.len(),
                read_length,
                modified_before: before.modified().ok(),
                modified_after: after.modified().ok(),
                digest_a,
                digest_b,
            }))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(LookupError::BrowserHistoryUnreadable),
    }
}

fn file_content_matches(left: &FileStamp, right: &FileStamp) -> bool {
    left.read_length == right.read_length
        && left.digest_a == right.digest_a
        && left.digest_b == right.digest_b
}

fn stamp_is_stable(stamp: &FileStamp) -> bool {
    stamp.length_before == stamp.length_after
        && stamp.length_after == stamp.read_length
        && stamp.modified_before == stamp.modified_after
}

struct TemporaryDirectory {
    path: PathBuf,
    database_path: Option<PathBuf>,
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return;
        };
        if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
            return;
        }
        if let Some(database_path) = &self.database_path {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let path = if suffix.is_empty() {
                    database_path.clone()
                } else {
                    sidecar_path(database_path, suffix)
                };
                let _ = fs::remove_file(path);
            }
        }
        let _ = fs::remove_dir(&self.path);
    }
}

struct TemporarySnapshot {
    _directory: TemporaryDirectory,
    database_path: PathBuf,
}

fn stable_snapshot(source: &Path) -> Result<TemporarySnapshot, LookupError> {
    let wal = sidecar_path(source, "-wal");
    let journal = sidecar_path(source, "-journal");
    for attempt in 0..3 {
        if !rollback_journal_is_inactive(&journal)? {
            if attempt < 2 {
                thread::sleep(Duration::from_millis(25));
            }
            continue;
        }
        let database_length = path_length(source)?.ok_or(LookupError::BrowserHistoryUnreadable)?;
        let wal_length = path_length(&wal)?.unwrap_or(0);
        if database_length.saturating_add(wal_length) > MAX_SNAPSHOT_BYTES {
            return Err(LookupError::BrowserHistoryUnreadable);
        }
        let Some(database_before) = file_stamp(source)? else {
            return Err(LookupError::BrowserHistoryUnreadable);
        };
        let wal_before = file_stamp(&wal)?;
        if !stamp_is_stable(&database_before)
            || wal_before
                .as_ref()
                .is_some_and(|stamp| !stamp_is_stable(stamp))
        {
            if attempt < 2 {
                thread::sleep(Duration::from_millis(25));
            }
            continue;
        }
        let snapshot_bytes = database_before
            .read_length
            .saturating_add(wal_before.as_ref().map_or(0, |stamp| stamp.read_length));
        if snapshot_bytes > MAX_SNAPSHOT_BYTES {
            return Err(LookupError::BrowserHistoryUnreadable);
        }
        let mut directory = create_temp_directory()?;
        let database_name = source
            .file_name()
            .ok_or(LookupError::BrowserHistoryUnreadable)?;
        let database_path = directory.path.join(database_name);
        directory.database_path = Some(database_path.clone());
        let copied =
            copy_bounded(source, &database_path, MAX_SNAPSHOT_BYTES).and_then(|database_bytes| {
                if wal_before.is_some() {
                    copy_bounded(
                        &wal,
                        &sidecar_path(&database_path, "-wal"),
                        MAX_SNAPSHOT_BYTES.saturating_sub(database_bytes),
                    )
                    .map(|_| ())
                } else {
                    Ok(())
                }
            });
        if copied.is_ok() {
            let database_copy = file_stamp(&database_path)?;
            let wal_copy = if wal_before.is_some() {
                file_stamp(&sidecar_path(&database_path, "-wal"))?
            } else {
                None
            };
            let database_after = file_stamp(source)?;
            let wal_after = file_stamp(&wal)?;
            let stable = database_after.as_ref() == Some(&database_before)
                && wal_after == wal_before
                && rollback_journal_is_inactive(&journal)?
                && database_copy
                    .as_ref()
                    .is_some_and(|copy| file_content_matches(&database_before, copy))
                && match (&wal_before, &wal_copy) {
                    (Some(before), Some(copy)) => file_content_matches(before, copy),
                    (None, None) => true,
                    _ => false,
                };
            if stable {
                return Ok(TemporarySnapshot {
                    _directory: directory,
                    database_path,
                });
            }
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(25));
        }
    }
    Err(LookupError::BrowserHistoryUnreadable)
}

fn rollback_journal_is_inactive(path: &Path) -> Result<bool, LookupError> {
    let mut journal = match fs::File::open(path) {
        Ok(journal) => journal,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(_) => return Err(LookupError::BrowserHistoryUnreadable),
    };
    if journal
        .metadata()
        .map_err(|_| LookupError::BrowserHistoryUnreadable)?
        .len()
        == 0
    {
        return Ok(true);
    }

    // SQLite can retain a rollback journal after commit and zero its 28-byte
    // header. A nonzero or partial header may belong to a transaction in flight.
    let mut header = [0; 28];
    match journal.read_exact(&mut header) {
        Ok(()) => Ok(header.iter().all(|byte| *byte == 0)),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(_) => Err(LookupError::BrowserHistoryUnreadable),
    }
}

fn copy_bounded(
    source: &Path,
    destination: &Path,
    remaining_limit: u64,
) -> Result<u64, LookupError> {
    let mut input = fs::File::open(source).map_err(|_| LookupError::BrowserHistoryUnreadable)?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|_| LookupError::BrowserHistoryUnreadable)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut copied = 0u64;
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|_| LookupError::BrowserHistoryUnreadable)?;
        if read == 0 {
            break;
        }
        let next = copied.saturating_add(read as u64);
        if next > remaining_limit {
            return Err(LookupError::BrowserHistoryUnreadable);
        }
        output
            .write_all(&buffer[..read])
            .map_err(|_| LookupError::BrowserHistoryUnreadable)?;
        copied = next;
    }
    output
        .flush()
        .map_err(|_| LookupError::BrowserHistoryUnreadable)?;
    Ok(copied)
}

fn sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut filename = database.file_name().unwrap_or_default().to_os_string();
    filename.push(suffix);
    database.with_file_name(filename)
}

fn path_length(path: &Path) -> Result<Option<u64>, LookupError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(LookupError::BrowserHistoryUnreadable),
    }
}

fn create_temp_directory() -> Result<TemporaryDirectory, LookupError> {
    for _ in 0..32 {
        let serial = NEXT_TEMP_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "Darkboard-Youtube-History-{}-{serial}",
            std::process::id()
        ));
        match fs::create_dir(&directory) {
            Ok(()) => {
                return Ok(TemporaryDirectory {
                    path: directory,
                    database_path: None,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(LookupError::BrowserHistoryUnreadable),
        }
    }
    Err(LookupError::BrowserHistoryUnreadable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_from_snapshot_when_chromium_keeps_a_rollback_journal() {
        type Exec = unsafe extern "C" fn(
            *mut DatabaseHandle,
            *const c_char,
            Option<
                unsafe extern "C" fn(
                    *mut c_void,
                    c_int,
                    *mut *mut c_char,
                    *mut *mut c_char,
                ) -> c_int,
            >,
            *mut c_void,
            *mut *mut c_char,
        ) -> c_int;

        let api = SqliteApi::load().unwrap();
        let exec: Exec = unsafe { load_symbol(api.module, b"sqlite3_exec\0") }.unwrap();
        let mut directory = create_temp_directory().unwrap();
        let path = directory.path.join("History");
        directory.database_path = Some(path.clone());
        let filename = CString::new(path.to_str().unwrap()).unwrap();
        let mut handle = std::ptr::null_mut();
        let result = unsafe {
            (api.open_v2)(
                filename.as_ptr(),
                &mut handle,
                0x0002 | 0x0004,
                std::ptr::null(),
            )
        };
        assert_eq!(result, SQLITE_OK);
        let writer = Database { api: &api, handle };
        let sql = c"PRAGMA journal_mode=PERSIST;
                    PRAGMA locking_mode=EXCLUSIVE;
                    CREATE TABLE urls (id INTEGER PRIMARY KEY, title TEXT, url TEXT);
                    CREATE TABLE visits (url INTEGER, visit_time INTEGER);
                    INSERT INTO urls VALUES (1, 'Match - YouTube', 'https://www.youtube.com/watch?v=dQw4w9WgXcQ');
                    INSERT INTO visits VALUES (1, 200);";
        assert_eq!(
            unsafe {
                exec(
                    writer.handle,
                    sql.as_ptr(),
                    None,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            SQLITE_OK
        );
        assert!(
            path_length(&sidecar_path(&path, "-journal"))
                .unwrap()
                .unwrap()
                > 28
        );
        let titles = exact_title_variants("Match");
        assert!(query_database(&api, &path, Dialect::Chromium, &titles, 100, 300, 0, 0).is_err());
        assert_eq!(
            query_profile_safely(&api, &path, Dialect::Chromium, &titles, 100, 300, 0, 0).unwrap(),
            BTreeSet::from(["dQw4w9WgXcQ".to_string()])
        );
    }

    #[test]
    fn refuses_snapshot_with_nonzero_rollback_journal_header() {
        let mut directory = create_temp_directory().unwrap();
        let path = directory.path.join("History");
        directory.database_path = Some(path.clone());
        fs::write(&path, b"database").unwrap();
        let mut journal = [0; 512];
        journal[16] = 1;
        fs::write(sidecar_path(&path, "-journal"), journal).unwrap();
        assert!(matches!(
            stable_snapshot(&path),
            Err(LookupError::BrowserHistoryUnreadable)
        ));
    }
}
