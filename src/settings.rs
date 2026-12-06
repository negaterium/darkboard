//! Versioned standalone settings with a parked background writer.
//!
//! Settings are deliberately independent of YASB configuration. The UI thread only loads once
//! during startup and publishes small snapshots to a coalescing writer; filesystem work never runs
//! from a Slint callback.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

pub const CURRENT_SCHEMA_VERSION: u32 = 3;
pub const DEFAULT_TAB: &str = "Dashboard";
pub const DEFAULT_ACCENT_THEME: &str = "cyan";
pub const DEFAULT_SEARCH_BROWSER: &str = "brave";
pub const DEFAULT_SEARCH_URL: &str = "https://duckduckgo.com/?q=";
const KNOWN_ACCENT_THEMES: [&str; 4] = ["cyan", "violet", "blue", "rog"];
const KNOWN_SEARCH_BROWSERS: [&str; 4] = ["brave", "firefox", "internet-explorer", "chrome"];
/// Upper-limit defaults, matching the temperature badge thresholds they replace.
pub const DEFAULT_CPU_TEMP_LIMIT_C: f32 = 75.0;
pub const DEFAULT_GPU_TEMP_LIMIT_C: f32 = 80.0;
pub const MIN_TEMP_LIMIT_C: f32 = 0.0;
pub const MAX_TEMP_LIMIT_C: f32 = 150.0;

/// Clamp a user-entered limit into range. Non-finite values fall back to `fallback`.
pub fn sanitize_temp_limit_c(value: f32, fallback: f32) -> f32 {
    if !value.is_finite() {
        fallback
    } else {
        value.clamp(MIN_TEMP_LIMIT_C, MAX_TEMP_LIMIT_C)
    }
}

/// Whether `value` is a usable temperature limit (in range and finite).
pub fn temp_limit_in_range(value: f32) -> bool {
    value.is_finite() && (MIN_TEMP_LIMIT_C..=MAX_TEMP_LIMIT_C).contains(&value)
}

/// Last known physical window geometry.
///
/// Coordinates are screen pixels, matching Slint's `Window::position()` and `Window::size()`
/// values.  The DPI is stored with the geometry so a restore can preserve the logical size when
/// the dashboard is reopened on a monitor with a different scale factor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
}

impl WindowGeometry {
    pub const MIN_WIDTH: u32 = 640;
    pub const MIN_HEIGHT: u32 = 360;
    pub const MAX_WIDTH: u32 = 16_384;
    pub const MAX_HEIGHT: u32 = 16_384;

    pub const fn new(x: i32, y: i32, width: u32, height: u32, dpi: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
            dpi,
        }
    }

    /// Reject impossible/corrupt values while keeping the restore path allocation-free.
    pub fn sanitized(self) -> Option<Self> {
        if !(Self::MIN_WIDTH..=Self::MAX_WIDTH).contains(&self.width)
            || !(Self::MIN_HEIGHT..=Self::MAX_HEIGHT).contains(&self.height)
        {
            return None;
        }
        Some(Self {
            dpi: self.dpi.clamp(48, 768),
            ..self
        })
    }
}

const KNOWN_TABS: [&str; 7] = [
    "Dashboard",
    "Media",
    "Weather",
    "Utilities",
    "Performance",
    "Home Lab",
    "AI",
];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct AppSettings {
    pub schema_version: u32,
    pub selected_tab: String,
    pub larger_text: bool,
    pub light_theme: bool,
    pub accent_theme: String,
    pub remember_last_tab: bool,
    pub media_selection: String,
    #[serde(default)]
    pub window_geometry: Option<WindowGeometry>,
    #[serde(default = "default_cpu_temp_limit_c")]
    pub cpu_temp_limit_c: f32,
    #[serde(default = "default_gpu_temp_limit_c")]
    pub gpu_temp_limit_c: f32,
    #[serde(default = "default_search_browser")]
    pub search_browser: String,
    #[serde(default = "default_search_url")]
    pub search_url: String,
}

fn default_cpu_temp_limit_c() -> f32 {
    DEFAULT_CPU_TEMP_LIMIT_C
}

fn default_gpu_temp_limit_c() -> f32 {
    DEFAULT_GPU_TEMP_LIMIT_C
}

fn default_search_browser() -> String {
    DEFAULT_SEARCH_BROWSER.to_string()
}

fn default_search_url() -> String {
    DEFAULT_SEARCH_URL.to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            selected_tab: DEFAULT_TAB.to_string(),
            larger_text: false,
            light_theme: false,
            accent_theme: DEFAULT_ACCENT_THEME.to_string(),
            remember_last_tab: true,
            media_selection: "auto".to_string(),
            window_geometry: None,
            cpu_temp_limit_c: DEFAULT_CPU_TEMP_LIMIT_C,
            gpu_temp_limit_c: DEFAULT_GPU_TEMP_LIMIT_C,
            search_browser: DEFAULT_SEARCH_BROWSER.to_string(),
            search_url: DEFAULT_SEARCH_URL.to_string(),
        }
    }
}

impl AppSettings {
    pub fn for_runtime(selected_tab: &str, larger_text: bool) -> Self {
        Self::for_runtime_with_media(selected_tab, larger_text, "auto")
    }

    pub fn for_runtime_with_media(
        selected_tab: &str,
        larger_text: bool,
        media_selection: &str,
    ) -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            selected_tab: sanitize_tab(selected_tab).to_string(),
            larger_text,
            light_theme: false,
            accent_theme: DEFAULT_ACCENT_THEME.to_string(),
            remember_last_tab: true,
            media_selection: sanitize_media_selection(media_selection).to_string(),
            window_geometry: None,
            cpu_temp_limit_c: DEFAULT_CPU_TEMP_LIMIT_C,
            gpu_temp_limit_c: DEFAULT_GPU_TEMP_LIMIT_C,
            search_browser: DEFAULT_SEARCH_BROWSER.to_string(),
            search_url: DEFAULT_SEARCH_URL.to_string(),
        }
    }

    pub fn with_light_theme(mut self, enabled: bool) -> Self {
        self.light_theme = enabled;
        self
    }

    pub fn with_accent_theme(mut self, accent_theme: &str) -> Self {
        self.accent_theme = sanitize_accent_theme(accent_theme).to_string();
        self
    }

    pub fn with_remember_last_tab(mut self, enabled: bool) -> Self {
        self.remember_last_tab = enabled;
        self
    }

    pub fn with_temperature_limits(mut self, cpu: f32, gpu: f32) -> Self {
        self.cpu_temp_limit_c = sanitize_temp_limit_c(cpu, DEFAULT_CPU_TEMP_LIMIT_C);
        self.gpu_temp_limit_c = sanitize_temp_limit_c(gpu, DEFAULT_GPU_TEMP_LIMIT_C);
        self
    }

    pub fn with_window_geometry(mut self, geometry: Option<WindowGeometry>) -> Self {
        self.window_geometry = geometry.and_then(WindowGeometry::sanitized);
        self
    }

    pub fn with_search_preferences(mut self, browser: &str, url: &str) -> Self {
        self.search_browser = sanitize_search_browser(browser).to_string();
        self.search_url = sanitize_search_url(url);
        self
    }

    fn sanitize(mut self) -> Self {
        self.schema_version = CURRENT_SCHEMA_VERSION;
        self.selected_tab = sanitize_tab(&self.selected_tab).to_string();
        self.media_selection = sanitize_media_selection(&self.media_selection).to_string();
        self.accent_theme = sanitize_accent_theme(&self.accent_theme).to_string();
        self.window_geometry = self.window_geometry.and_then(WindowGeometry::sanitized);
        self.cpu_temp_limit_c =
            sanitize_temp_limit_c(self.cpu_temp_limit_c, DEFAULT_CPU_TEMP_LIMIT_C);
        self.gpu_temp_limit_c =
            sanitize_temp_limit_c(self.gpu_temp_limit_c, DEFAULT_GPU_TEMP_LIMIT_C);
        self.search_browser = sanitize_search_browser(&self.search_browser).to_string();
        self.search_url = sanitize_search_url(&self.search_url);
        self
    }
}

pub fn is_known_tab(tab: &str) -> bool {
    KNOWN_TABS.contains(&tab)
}

fn sanitize_tab(tab: &str) -> &str {
    if is_known_tab(tab) { tab } else { DEFAULT_TAB }
}

fn sanitize_accent_theme(value: &str) -> &str {
    if KNOWN_ACCENT_THEMES.contains(&value) {
        value
    } else {
        DEFAULT_ACCENT_THEME
    }
}

fn sanitize_media_selection(value: &str) -> &str {
    let value = value.trim();
    if value.eq_ignore_ascii_case("prefer-musicbee") || value.eq_ignore_ascii_case("musicbee") {
        "prefer-musicbee"
    } else if value.strip_prefix("explicit:").is_some_and(|session_id| {
        let session_id = session_id.trim();
        !session_id.is_empty()
            && session_id.chars().count() <= 256
            && !session_id.chars().any(char::is_control)
    }) {
        value
    } else {
        "auto"
    }
}

pub fn sanitize_search_browser(value: &str) -> &str {
    KNOWN_SEARCH_BROWSERS
        .iter()
        .copied()
        .find(|browser| value.trim().eq_ignore_ascii_case(browser))
        .unwrap_or(DEFAULT_SEARCH_BROWSER)
}

pub fn search_url_is_valid(value: &str) -> bool {
    let value = value.trim();
    value.chars().count() <= 2_048
        && (value.starts_with("http://") || value.starts_with("https://"))
        && !value.chars().any(|character| character.is_control() || character.is_whitespace())
        && (value.contains("{query}")
            || value.ends_with('=')
            || value.ends_with('?')
            || value.ends_with('&'))
}

pub fn sanitize_search_url(value: &str) -> String {
    let value = value.trim();
    if search_url_is_valid(value) {
        value.to_string()
    } else {
        DEFAULT_SEARCH_URL.to_string()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoadStatus {
    Missing,
    Loaded,
    RecoveredCorrupt,
    FutureSchema(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoadedSettings {
    pub path: PathBuf,
    pub settings: AppSettings,
    pub status: LoadStatus,
    /// A newer schema must not be overwritten by an older binary.
    pub writable: bool,
}

pub fn settings_path() -> PathBuf {
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("Darkboard")
            .join("settings.json");
    }

    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Darkboard")
        .join("settings.json")
}

/// Local dock visibility preferences. Overview and Preferences are always pinned.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct DockPins {
    #[serde(deserialize_with = "DockPins::deserialize_hidden")]
    hidden: BTreeSet<String>,
}

impl DockPins {
    pub fn path() -> PathBuf {
        settings_path().with_file_name("dock-pins.json")
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(serde_json::from_str(&text)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_json_atomic(path, self)
    }

    pub fn is_pinned(&self, id: &str) -> bool {
        !Self::is_editable(id) || !self.hidden.contains(id)
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) {
        if !Self::is_editable(id) {
            return;
        }
        if pinned {
            self.hidden.remove(id);
        } else {
            self.hidden.insert(id.to_owned());
        }
    }

    pub fn is_editable(id: &str) -> bool {
        matches!(
            id,
            "Media"
                | "AI"
                | "Performance"
                | "Weather"
                | "Home Lab"
                | "Utilities"
                | "todo"
                | "notes"
                | "calendar"
                | "reminders"
                | "timer"
                | "clipboard"
                | "terminal"
                | "calculator"
                | "water"
                | "youtube"
        )
    }

    fn deserialize_hidden<'de, D>(deserializer: D) -> Result<BTreeSet<String>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut hidden = BTreeSet::<String>::deserialize(deserializer)?;
        hidden.retain(|id| Self::is_editable(id));
        Ok(hidden)
    }
}

struct DockPinsWriterState {
    pending: Option<DockPins>,
    stopping: bool,
}

/// Writes customized dock shortcuts away from the UI thread and coalesces rapid changes.
pub struct DockPinsWriter {
    shared: Arc<(Mutex<DockPinsWriterState>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DockPinsWriter {
    pub fn new(
        path: PathBuf,
        on_write: impl Fn(bool) + Send + 'static,
    ) -> io::Result<Self> {
        let shared = Arc::new((
            Mutex::new(DockPinsWriterState {
                pending: None,
                stopping: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let worker_path = path.clone();
        let thread = thread::Builder::new()
            .name("darkboard-dock-pins".into())
            .spawn(move || {
                dock_pins_writer_loop(worker_shared, worker_path, Box::new(on_write))
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn submit(&self, pins: DockPins) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().expect("dock pins writer mutex poisoned");
        state.pending = Some(pins);
        wake.notify_one();
    }
}

fn dock_pins_writer_loop(
    shared: Arc<(Mutex<DockPinsWriterState>, Condvar)>,
    path: PathBuf,
    on_write: Box<dyn Fn(bool) + Send>,
) {
    let (lock, wake) = &*shared;
    loop {
        let pending = {
            let mut state = lock.lock().expect("dock pins writer mutex poisoned");
            while state.pending.is_none() && !state.stopping {
                state = wake.wait(state).expect("dock pins writer mutex poisoned");
            }
            if state.pending.is_none() && state.stopping {
                return;
            }
            state.pending.take()
        };
        if let Some(pins) = pending {
            let result = pins.save(&path);
            if let Err(error) = &result {
                eprintln!("dock shortcuts save failed: {error}");
            }
            on_write(result.is_ok());
        }
    }
}

impl Drop for DockPinsWriter {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            state.stopping = true;
            wake.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn load() -> LoadedSettings {
    load_from(&settings_path())
}

pub fn load_from(path: &Path) -> LoadedSettings {
    let missing = || LoadedSettings {
        path: path.to_path_buf(),
        settings: AppSettings::default(),
        status: LoadStatus::Missing,
        writable: true,
    };

    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return missing(),
        Err(_) => {
            return LoadedSettings {
                path: path.to_path_buf(),
                settings: AppSettings::default(),
                status: LoadStatus::RecoveredCorrupt,
                writable: true,
            };
        }
    };

    let parsed = match serde_json::from_str::<AppSettings>(&text) {
        Ok(settings) => settings,
        Err(_) => {
            return LoadedSettings {
                path: path.to_path_buf(),
                settings: AppSettings::default(),
                status: LoadStatus::RecoveredCorrupt,
                writable: true,
            };
        }
    };

    if parsed.schema_version > CURRENT_SCHEMA_VERSION {
        let version = parsed.schema_version;
        return LoadedSettings {
            path: path.to_path_buf(),
            settings: parsed,
            status: LoadStatus::FutureSchema(version),
            writable: false,
        };
    }

    LoadedSettings {
        path: path.to_path_buf(),
        settings: parsed.sanitize(),
        status: LoadStatus::Loaded,
        writable: true,
    }
}

pub fn save_atomic(path: &Path, settings: &AppSettings) -> io::Result<()> {
    write_json_atomic(path, &settings.clone().sanitize())
}

const MAX_PORTABLE_SETTINGS_BYTES: u64 = 64 * 1024;

/// Read and strictly validate a portable preferences export.
///
/// Imports are intentionally limited to AppSettings. Unknown keys are rejected so an unrelated
/// bundle (for example one containing provider credentials) cannot be mistaken for this file.
pub fn import_from(path: &Path) -> Result<AppSettings, String> {
    let file = fs::File::open(path)
        .map_err(|error| format!("Could not read the selected file: {error}"))?;
    if !file
        .metadata()
        .map_err(|error| format!("Could not inspect the selected file: {error}"))?
        .is_file()
    {
        return Err("Select a Darkboard preferences JSON file.".into());
    }

    let mut text = String::new();
    file.take(MAX_PORTABLE_SETTINGS_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("Could not read the selected file: {error}"))?;
    if text.len() as u64 > MAX_PORTABLE_SETTINGS_BYTES {
        return Err("The selected preferences file is larger than 64 KiB.".into());
    }

    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|_| "The selected file is not valid JSON.".to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "The selected file is not a Darkboard preferences export.".to_string())?;
    let schema_version = object
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .ok_or_else(|| "The selected file has no supported Darkboard schema version.".to_string())?;
    if schema_version > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "The selected file uses newer settings schema {schema_version}."
        ));
    }
    if !matches!(schema_version, 1 | 2 | CURRENT_SCHEMA_VERSION) {
        return Err(format!(
            "Settings schema {schema_version} cannot be imported."
        ));
    }

    const ALLOWED_FIELDS: [&str; 12] = [
        "schema_version",
        "selected_tab",
        "larger_text",
        "light_theme",
        "accent_theme",
        "remember_last_tab",
        "media_selection",
        "window_geometry",
        "cpu_temp_limit_c",
        "gpu_temp_limit_c",
        "search_browser",
        "search_url",
    ];
    if object
        .keys()
        .any(|key| !ALLOWED_FIELDS.contains(&key.as_str()))
    {
        return Err("The file contains fields outside Darkboard preferences.".into());
    }
    if schema_version == 1 && object.contains_key("accent_theme") {
        return Err("The selected file does not match Darkboard settings schema 1.".into());
    }
    if schema_version < 3
        && (object.contains_key("cpu_temp_limit_c") || object.contains_key("gpu_temp_limit_c"))
    {
        return Err(format!(
            "The selected file does not match Darkboard settings schema {schema_version}."
        ));
    }
    if let Some(geometry) = object.get("window_geometry").filter(|value| !value.is_null()) {
        let geometry = geometry
            .as_object()
            .ok_or_else(|| "The selected file has invalid window geometry.".to_string())?;
        const GEOMETRY_FIELDS: [&str; 5] = ["x", "y", "width", "height", "dpi"];
        if geometry
            .keys()
            .any(|key| !GEOMETRY_FIELDS.contains(&key.as_str()))
            || GEOMETRY_FIELDS.iter().any(|field| !geometry.contains_key(*field))
        {
            return Err("The selected file has unsupported window geometry fields.".into());
        }
    }

    let mut required_fields = vec![
        "schema_version",
        "selected_tab",
        "larger_text",
        "light_theme",
        "remember_last_tab",
        "media_selection",
    ];
    if schema_version >= 2 {
        required_fields.push("accent_theme");
    }
    if schema_version >= 3 {
        required_fields.push("cpu_temp_limit_c");
        required_fields.push("gpu_temp_limit_c");
    }
    if required_fields
        .iter()
        .any(|field| !object.contains_key(*field))
    {
        return Err("The selected file is missing required Darkboard preferences.".into());
    }

    let settings: AppSettings = serde_json::from_value(value)
        .map_err(|_| "The selected file has invalid Darkboard preference values.".to_string())?;
    if !is_known_tab(&settings.selected_tab) {
        return Err("The selected file names an unknown Darkboard tab.".into());
    }
    if !KNOWN_ACCENT_THEMES.contains(&settings.accent_theme.as_str()) {
        return Err("The selected file names an unsupported accent.".into());
    }
    if sanitize_media_selection(&settings.media_selection) == "auto"
        && !settings
            .media_selection
            .trim()
            .eq_ignore_ascii_case("auto")
    {
        return Err("The selected file has an unsupported media preference.".into());
    }
    if settings
        .window_geometry
        .is_some_and(|geometry| geometry.sanitized().is_none())
    {
        return Err("The selected file has invalid window dimensions.".into());
    }
    if !temp_limit_in_range(settings.cpu_temp_limit_c)
        || !temp_limit_in_range(settings.gpu_temp_limit_c)
    {
        return Err("The selected file has an unsupported temperature limit.".into());
    }
    Ok(settings.sanitize())
}
/// Save a dated recovery copy next to the active settings file before an import is applied.
pub fn create_import_backup(
    settings_path: &Path,
    current: &AppSettings,
) -> io::Result<PathBuf> {
    let parent = settings_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "settings path has no parent")
    })?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let backup_path = parent.join(format!(
        "settings-before-import-{stamp}-{}.json",
        std::process::id()
    ));
    save_atomic(&backup_path, current)?;
    Ok(backup_path)
}

/// Persists a serializable value via a temporary sibling file and atomic rename.
pub fn write_json_atomic(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "settings path has no parent",
        ));
    };
    fs::create_dir_all(parent)?;
    let temporary_path = path.with_extension(format!(
        "json.tmp.{}.{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let serialized = serde_json::to_vec_pretty(value)?;
    let write_result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary_path)?;
        file.write_all(&serialized)?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        match fs::rename(&temporary_path, path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                // Windows rename does not replace an existing file. The exact destination is
                // removed only after the complete temporary file is durable.
                fs::remove_file(path)?;
                fs::rename(&temporary_path, path)
            }
            Err(error) => Err(error),
        }
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    write_result
}

struct PendingWrite {
    path: PathBuf,
    settings: AppSettings,
}

struct WriterState {
    pending: Option<PendingWrite>,
    stopping: bool,
}

/// Coalesces settings changes and performs atomic writes on one parked worker thread.
pub struct SettingsWriter {
    shared: Arc<(Mutex<WriterState>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SettingsWriter {
    pub fn new(path: PathBuf) -> Self {
        let shared = Arc::new((
            Mutex::new(WriterState {
                pending: None,
                stopping: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let thread = thread::spawn(move || writer_loop(worker_shared, path));
        Self {
            shared,
            thread: Some(thread),
        }
    }

    pub fn submit(&self, settings: AppSettings) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().expect("settings writer mutex poisoned");
        let path = state.pending.as_ref().map(|pending| pending.path.clone());
        state.pending = Some(PendingWrite {
            path: path.unwrap_or_default(),
            settings,
        });
        wake.notify_one();
    }
}

fn writer_loop(shared: Arc<(Mutex<WriterState>, Condvar)>, path: PathBuf) {
    let (lock, wake) = &*shared;
    loop {
        let pending = {
            let mut state = lock.lock().expect("settings writer mutex poisoned");
            while state.pending.is_none() && !state.stopping {
                state = wake.wait(state).expect("settings writer mutex poisoned");
            }
            if state.pending.is_none() && state.stopping {
                return;
            }
            state.pending.take().map(|mut pending| {
                pending.path = path.clone();
                pending
            })
        };
        if let Some(pending) = pending
            && let Err(error) = save_atomic(&pending.path, &pending.settings)
        {
            eprintln!("settings save failed: {error}");
        }
    }
}

impl Drop for SettingsWriter {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        if let Ok(mut state) = lock.lock() {
            state.stopping = true;
            wake.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AppSettings, CURRENT_SCHEMA_VERSION, DEFAULT_ACCENT_THEME, DEFAULT_CPU_TEMP_LIMIT_C,
        DEFAULT_GPU_TEMP_LIMIT_C, DEFAULT_SEARCH_BROWSER, DEFAULT_SEARCH_URL, DockPins,
        LoadStatus, MAX_TEMP_LIMIT_C, WindowGeometry, import_from, load_from, save_atomic,
    };
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "darkboard-settings-test-{name}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    }

    #[test]
    fn missing_settings_use_standalone_defaults() {
        let loaded = load_from(&temp_path("missing"));
        assert_eq!(loaded.status, LoadStatus::Missing);
        assert!(loaded.writable);
        assert_eq!(loaded.settings, AppSettings::default());
    }

    #[test]
    fn dock_pins_filter_hidden_ids_and_restore_defaults_across_reloads() {
        let directory = temp_path("dock-pins");
        let settings = directory.join("settings.json");
        let path = directory.join("dock-pins.json");
        save_atomic(&settings, &AppSettings::default()).unwrap();
        assert_eq!(DockPins::load(&path).unwrap(), DockPins::default());

        fs::write(
            &path,
            r#"{"hidden":["Dashboard","todo","todo","Utilities","preferences","Notes","unknown"]}"#,
        )
        .unwrap();
        let mut pins = DockPins::load(&path).unwrap();
        let mut expected = DockPins::default();
        for id in ["todo", "Utilities", "Notes"] {
            expected.set_pinned(id, false);
        }
        assert_eq!(pins, expected);
        assert!(pins.is_pinned("Dashboard"));
        for id in ["Dashboard", "preferences", "unknown"] {
            pins.set_pinned(id, false);
            assert!(pins.is_pinned(id));
        }
        pins.set_pinned("Weather", false);
        pins.save(&path).unwrap();
        let reloaded = DockPins::load(&path).unwrap();
        assert_eq!(reloaded, pins);
        assert!(!reloaded.is_pinned("Weather"));
        assert!(!reloaded.is_pinned("todo"));
        assert!(!reloaded.is_pinned("Utilities"));
        assert!(reloaded.is_pinned("preferences"));
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("preferences"));
        assert!(!saved.contains("Dashboard"));
        assert!(reloaded.is_pinned("notes"));

        DockPins::default().save(&path).unwrap();
        assert_eq!(DockPins::load(&path).unwrap(), DockPins::default());
        assert_eq!(load_from(&settings).settings, AppSettings::default());
        fs::remove_file(path).unwrap();
        fs::remove_file(settings).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn dock_pin_editability_excludes_permanent_items() {
        assert!(!DockPins::is_editable("Dashboard"));
        assert!(!DockPins::is_editable("preferences"));
        for id in [
            "Media", "AI", "Performance", "Weather", "Home Lab", "Utilities", "todo",
            "notes", "calendar", "reminders", "timer", "clipboard", "terminal",
            "calculator", "water", "youtube",
        ] {
            assert!(DockPins::is_editable(id), "dock icon should be editable: {id}");
        }
    }

    #[test]
    fn legacy_permanent_pins_are_filtered_even_with_duplicates() {
        let pins: DockPins = serde_json::from_str(
            r#"{"hidden":["preferences","Dashboard","preferences","todo","Dashboard"]}"#,
        )
        .unwrap();
        assert!(pins.is_pinned("Dashboard"));
        assert!(pins.is_pinned("preferences"));
        assert!(!pins.is_pinned("todo"));
        assert_eq!(serde_json::to_value(&pins).unwrap(), serde_json::json!({"hidden": ["todo"]}));

        let mut pins = pins;
        for id in ["Dashboard", "preferences"] {
            pins.set_pinned(id, false);
            pins.set_pinned(id, true);
            pins.set_pinned(id, false);
            assert!(pins.is_pinned(id));
        }
        assert_eq!(serde_json::to_value(&pins).unwrap(), serde_json::json!({"hidden": ["todo"]}));
    }

    #[test]
    fn corrupt_settings_recover_without_panicking() {
        let path = temp_path("corrupt");
        fs::write(&path, b"not-json").unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.status, LoadStatus::RecoveredCorrupt);
        assert!(loaded.writable);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn future_schema_is_not_overwritten() {
        let path = temp_path("future");
        fs::write(
            &path,
            format!(
                "{{\"schema_version\":{},\"selected_tab\":\"Weather\",\"larger_text\":true}}",
                CURRENT_SCHEMA_VERSION + 1
            ),
        )
        .unwrap();
        let loaded = load_from(&path);
        assert_eq!(
            loaded.status,
            LoadStatus::FutureSchema(CURRENT_SCHEMA_VERSION + 1)
        );
        assert!(!loaded.writable);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn invalid_tab_is_sanitized_and_save_is_readable() {
        let path = temp_path("roundtrip");
        let settings = AppSettings {
            schema_version: 0,
            selected_tab: "Unknown".to_string(),
            larger_text: true,
            light_theme: true,
            accent_theme: DEFAULT_ACCENT_THEME.to_string(),
            remember_last_tab: false,
            media_selection: "musicbee".to_string(),
            window_geometry: Some(WindowGeometry::new(100, 200, 1_200, 700, 144)),
            cpu_temp_limit_c: 60.0,
            gpu_temp_limit_c: 90.0,
            search_browser: "chrome".to_string(),
            search_url: "https://example.com/search?q={query}".to_string(),
        };
        save_atomic(&path, &settings).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.status, LoadStatus::Loaded);
        assert_eq!(loaded.settings.selected_tab, "Dashboard");
        assert!(loaded.settings.larger_text);
        assert!(loaded.settings.light_theme);
        assert!(!loaded.settings.remember_last_tab);
        assert_eq!(loaded.settings.media_selection, "prefer-musicbee");
        assert_eq!(
            loaded.settings.window_geometry,
            Some(WindowGeometry::new(100, 200, 1_200, 700, 144))
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rog_accent_round_trips_and_unknown_values_fall_back() {
        let path = temp_path("rog-accent-roundtrip");
        let settings = AppSettings::default().with_accent_theme("rog");
        save_atomic(&path, &settings).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.status, LoadStatus::Loaded);
        assert_eq!(loaded.settings.accent_theme, "rog");
        let _ = fs::remove_file(path);

        let path = temp_path("rog-accent-import");
        let file = serde_json::json!({
            "schema_version": CURRENT_SCHEMA_VERSION,
            "selected_tab": "Dashboard",
            "larger_text": false,
            "light_theme": false,
            "accent_theme": "rog",
            "remember_last_tab": true,
            "media_selection": "auto",
            "cpu_temp_limit_c": 75.0,
            "gpu_temp_limit_c": 80.0,
        });
        fs::write(&path, file.to_string()).unwrap();
        assert_eq!(import_from(&path).unwrap().accent_theme, "rog");
        let _ = fs::remove_file(path);

        assert_eq!(
            AppSettings::default()
                .with_accent_theme("not-a-theme")
                .accent_theme,
            DEFAULT_ACCENT_THEME
        );
    }

    #[test]
    fn legacy_settings_load_with_default_temperature_limits() {
        let path = temp_path("legacy-settings");
        fs::write(
            &path,
            r#"{
                "schema_version": 2,
                "selected_tab": "Performance",
                "larger_text": true,
                "light_theme": false,
                "accent_theme": "cyan",
                "remember_last_tab": true,
                "media_selection": "auto"
            }"#,
        )
        .unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.status, LoadStatus::Loaded);
        assert_eq!(loaded.settings.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(loaded.settings.cpu_temp_limit_c, DEFAULT_CPU_TEMP_LIMIT_C);
        assert_eq!(loaded.settings.gpu_temp_limit_c, DEFAULT_GPU_TEMP_LIMIT_C);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn search_preferences_round_trip_and_legacy_defaults() {
        let settings = AppSettings::default()
            .with_search_preferences("firefox", "https://example.com/search?q={query}");
        let path = temp_path("search-preferences");
        save_atomic(&path, &settings).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.settings.search_browser, "firefox");
        assert_eq!(loaded.settings.search_url, "https://example.com/search?q={query}");
        let _ = fs::remove_file(path);

        let path = temp_path("search-preferences-legacy");
        fs::write(
            &path,
            r#"{
                "schema_version": 2,
                "selected_tab": "Dashboard",
                "larger_text": false,
                "light_theme": false,
                "accent_theme": "cyan",
                "remember_last_tab": true,
                "media_selection": "auto"
            }"#,
        )
        .unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.settings.search_browser, DEFAULT_SEARCH_BROWSER);
        assert_eq!(loaded.settings.search_url, DEFAULT_SEARCH_URL);
        let _ = fs::remove_file(path);

        let sanitized = AppSettings::default().with_search_preferences(
            "not-a-browser",
            "file:///not-a-search-template",
        );
        assert_eq!(sanitized.search_browser, DEFAULT_SEARCH_BROWSER);
        assert_eq!(sanitized.search_url, DEFAULT_SEARCH_URL);
    }

    #[test]
    fn invalid_geometry_is_dropped_and_dpi_is_bounded() {
        let path = temp_path("geometry");
        let settings = AppSettings::default()
            .with_window_geometry(Some(WindowGeometry::new(-200, 50, 1, 20_000, 0)));
        save_atomic(&path, &settings).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.settings.window_geometry, None);

        let settings = AppSettings::default()
            .with_window_geometry(Some(WindowGeometry::new(-200, 50, 1_200, 700, 2_000)));
        save_atomic(&path, &settings).unwrap();
        let loaded = load_from(&path);
        assert_eq!(
            loaded.settings.window_geometry,
            Some(WindowGeometry::new(-200, 50, 1_200, 700, 768))
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn temperature_limits_round_trip_and_clamp() {
        let settings = AppSettings::default().with_temperature_limits(65.0, 85.5);
        let path = temp_path("limits-roundtrip");
        save_atomic(&path, &settings).unwrap();
        let loaded = load_from(&path);
        assert_eq!(loaded.status, LoadStatus::Loaded);
        assert_eq!(loaded.settings.cpu_temp_limit_c, 65.0);
        assert_eq!(loaded.settings.gpu_temp_limit_c, 85.5);
        let _ = fs::remove_file(path);

        let settings = AppSettings::default().with_temperature_limits(999.0, f32::NAN);
        let sanitized = settings.sanitize();
        assert_eq!(sanitized.cpu_temp_limit_c, MAX_TEMP_LIMIT_C);
        assert_eq!(sanitized.gpu_temp_limit_c, DEFAULT_GPU_TEMP_LIMIT_C);
    }

    #[test]
    fn temperature_limits_reject_non_range_imports() {
        let path = temp_path("import-limits-ok");
        let file = AppSettings {
            schema_version: CURRENT_SCHEMA_VERSION,
            cpu_temp_limit_c: 72.0,
            gpu_temp_limit_c: 86.0,
            ..AppSettings::default()
        };
        fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        let imported = import_from(&path).unwrap();
        assert_eq!(imported.cpu_temp_limit_c, 72.0);
        assert_eq!(imported.gpu_temp_limit_c, 86.0);
        let _ = fs::remove_file(path);

        let path = temp_path("import-limits-schema-2");
        let file = serde_json::json!({
            "schema_version": 2,
            "selected_tab": "Dashboard",
            "larger_text": false,
            "light_theme": false,
            "accent_theme": "cyan",
            "remember_last_tab": true,
            "media_selection": "auto",
            "cpu_temp_limit_c": 75.0,
            "gpu_temp_limit_c": 80.0,
        });
        fs::write(&path, file.to_string()).unwrap();
        assert!(import_from(&path).unwrap_err().contains("does not match"));
        let _ = fs::remove_file(path);

        let path = temp_path("import-limits-missing");
        let file = serde_json::json!({
            "schema_version": 3,
            "selected_tab": "Dashboard",
            "larger_text": false,
            "light_theme": false,
            "accent_theme": "cyan",
            "remember_last_tab": true,
            "media_selection": "auto",
        });
        fs::write(&path, file.to_string()).unwrap();
        assert!(import_from(&path).unwrap_err().contains("missing required"));
        let _ = fs::remove_file(path);

        let path = temp_path("import-limits-out-of-range");
        let file = serde_json::json!({
            "schema_version": 3,
            "selected_tab": "Dashboard",
            "larger_text": false,
            "light_theme": false,
            "accent_theme": "cyan",
            "remember_last_tab": true,
            "media_selection": "auto",
            "cpu_temp_limit_c": 900.0,
            "gpu_temp_limit_c": 80.0,
        });
        fs::write(&path, file.to_string()).unwrap();
        assert!(import_from(&path).unwrap_err().contains("temperature limit"));
        let _ = fs::remove_file(path);

        let path = temp_path("import-legacy-schema-2");
        let file = serde_json::json!({
            "schema_version": 2,
            "selected_tab": "Dashboard",
            "larger_text": false,
            "light_theme": false,
            "accent_theme": "cyan",
            "remember_last_tab": true,
            "media_selection": "auto",
        });
        fs::write(&path, file.to_string()).unwrap();
        let imported = import_from(&path).unwrap();
        assert_eq!(imported.cpu_temp_limit_c, DEFAULT_CPU_TEMP_LIMIT_C);
        assert_eq!(imported.gpu_temp_limit_c, DEFAULT_GPU_TEMP_LIMIT_C);
        let _ = fs::remove_file(path);
    }
}
