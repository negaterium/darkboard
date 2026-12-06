//! Independent, safe utility actions for the Utilities tab.
//!
//! The catalog is static and bounded. Search only filters the catalog; launch
//! actions use explicit executable arguments, shell-folder identifiers, or
//! Windows URI handlers rather than interpolated shell commands.

use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderKind {
    Downloads,
    Documents,
    Desktop,
    Pictures,
    Home,
    DarkboardConfig,
    WorkspaceDownloads,
    Games,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UtilityKind {
    Settings(&'static str),
    Executable(&'static str),
    SingleInstanceExecutable {
        process_name: &'static str,
        program: &'static str,
    },
    WindowsApp(&'static str),
    Folder(FolderKind),
    ScreenCapture,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UtilityItem {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub group: &'static str,
    pub kind: UtilityKind,
}

const ITEMS: [UtilityItem; 23] = [
    UtilityItem {
        id: "settings",
        title: "Settings",
        description: "All Windows preferences",
        group: "Windows settings",
        kind: UtilityKind::Settings("ms-settings:"),
    },
    UtilityItem {
        id: "display",
        title: "Display",
        description: "Monitors, resolution, and scale",
        group: "Windows settings",
        kind: UtilityKind::Settings("ms-settings:display"),
    },
    UtilityItem {
        id: "sound",
        title: "Sound",
        description: "Speakers, microphone, and levels",
        group: "Windows settings",
        kind: UtilityKind::Settings("ms-settings:sound"),
    },
    UtilityItem {
        id: "network",
        title: "Network",
        description: "Ethernet, Wi-Fi, and VPN",
        group: "Windows settings",
        kind: UtilityKind::Settings("ms-settings:network-status"),
    },
    UtilityItem {
        id: "bluetooth",
        title: "Bluetooth",
        description: "Pair and manage your devices",
        group: "Windows settings",
        kind: UtilityKind::Settings("ms-settings:bluetooth"),
    },
    UtilityItem {
        id: "power",
        title: "Power & sleep",
        description: "Screen timeout and sleep settings",
        group: "Windows settings",
        kind: UtilityKind::Settings("ms-settings:powersleep"),
    },
    UtilityItem {
        id: "taskmgr",
        title: "Task Manager",
        description: "Inspect processes and resource usage",
        group: "Everyday tools",
        kind: UtilityKind::Executable("taskmgr.exe"),
    },
    UtilityItem {
        id: "warp",
        title: "Warp",
        description: "Open the Warp terminal",
        group: "Everyday tools",
        kind: UtilityKind::SingleInstanceExecutable {
            process_name: "warp.exe",
            program: "warp.exe",
        },
    },
    UtilityItem {
        id: "codex",
        title: "Codex",
        description: "Open the Codex CLI",
        group: "Everyday tools",
        kind: UtilityKind::WindowsApp("OpenAI.Codex_2p2nqsd0c76g0!App"),
    },
    UtilityItem {
        id: "explorer",
        title: "File Explorer",
        description: "Browse your files and drives",
        group: "Everyday tools",
        kind: UtilityKind::Executable("explorer.exe"),
    },
    UtilityItem {
        id: "terminal",
        title: "Terminal",
        description: "Open your default terminal profile",
        group: "Everyday tools",
        kind: UtilityKind::Executable("wt.exe"),
    },
    UtilityItem {
        id: "calculator",
        title: "Calculator",
        description: "Quick calculations and conversions",
        group: "Everyday tools",
        kind: UtilityKind::Executable("calc.exe"),
    },
    UtilityItem {
        id: "notepad",
        title: "Notepad",
        description: "Open a fresh note or text file",
        group: "Everyday tools",
        kind: UtilityKind::Executable("notepad.exe"),
    },
    UtilityItem {
        id: "notepad_plus_plus",
        title: "Notepad++",
        description: "Open Notepad++",
        group: "Everyday tools",
        kind: UtilityKind::Executable("notepad++.exe"),
    },
    UtilityItem {
        id: "capture",
        title: "Screen capture",
        description: "Select an area to capture",
        group: "Everyday tools",
        kind: UtilityKind::ScreenCapture,
    },
    UtilityItem {
        id: "downloads",
        title: "Downloads",
        description: "Recent downloads and saved files",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::Downloads),
    },
    UtilityItem {
        id: "games",
        title: "Games",
        description: r"Open D:\Games",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::Games),
    },
    UtilityItem {
        id: "documents",
        title: "Documents",
        description: "Your documents folder",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::Documents),
    },
    UtilityItem {
        id: "desktop",
        title: "Desktop",
        description: "Files on your Windows desktop",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::Desktop),
    },
    UtilityItem {
        id: "pictures",
        title: "Pictures",
        description: "Images and screenshots",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::Pictures),
    },
    UtilityItem {
        id: "home",
        title: "Home folder",
        description: "Your Windows user profile",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::Home),
    },
    UtilityItem {
        id: "darkboard_config",
        title: "Darkboard configuration",
        description: "Independent settings, cache, and provider data",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::DarkboardConfig),
    },
    UtilityItem {
        id: "workspace_downloads",
        title: "Workspace Downloads",
        description: r"Open D:\Downloads, or your Windows Downloads folder if it is unavailable.",
        group: "Places & workspace",
        kind: UtilityKind::Folder(FolderKind::WorkspaceDownloads),
    },
];

pub const LAUNCHER_SHORTCUT_SCHEMA_VERSION: u32 = 1;
pub const MAX_LAUNCHER_SHORTCUTS: usize = 64;
const MAX_SEARCH_QUERY_CHARS: usize = 512;
const MAX_LAUNCHER_SHORTCUTS_BYTES: u64 = 64 * 1024;
const MAX_SHORTCUT_TITLE_CHARS: usize = 80;
const MAX_SHORTCUT_TARGET_CHARS: usize = 2_048;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LauncherShortcutKind {
    Application,
    Folder,
    Url,
}

impl LauncherShortcutKind {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "application" | "app" => Ok(Self::Application),
            "folder" | "directory" => Ok(Self::Folder),
            "url" | "http" | "https" => Ok(Self::Url),
            _ => Err("Choose an application, folder, or HTTP(S) URL.".to_string()),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Application => "Application",
            Self::Folder => "Folder",
            Self::Url => "URL",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LauncherShortcut {
    pub id: String,
    pub title: String,
    pub target: String,
    pub kind: LauncherShortcutKind,
    #[serde(default)]
    pub favorite: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LauncherShortcuts {
    pub schema_version: u32,
    #[serde(default)]
    pub shortcuts: Vec<LauncherShortcut>,
}

impl Default for LauncherShortcuts {
    fn default() -> Self {
        Self {
            schema_version: LAUNCHER_SHORTCUT_SCHEMA_VERSION,
            shortcuts: Vec::new(),
        }
    }
}

impl LauncherShortcuts {
    pub fn path() -> PathBuf {
        crate::settings::settings_path().with_file_name("launcher-shortcuts.json")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(format!("Could not read launcher shortcuts: {error}")),
        };
        let metadata = file
            .metadata()
            .map_err(|error| format!("Could not inspect launcher shortcuts: {error}"))?;
        if !metadata.is_file() {
            return Err("Launcher shortcuts path is not a file.".to_string());
        }
        if metadata.len() > MAX_LAUNCHER_SHORTCUTS_BYTES {
            return Err("Launcher shortcuts file is larger than 64 KiB.".to_string());
        }
        let text = fs::read_to_string(path)
            .map_err(|error| format!("Could not read launcher shortcuts: {error}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| "Launcher shortcuts file is not valid JSON.".to_string())?;
        let object = value
            .as_object()
            .ok_or_else(|| "Launcher shortcuts file must contain an object.".to_string())?;
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "schema_version" | "shortcuts"))
        {
            return Err("Launcher shortcuts file contains unsupported fields.".to_string());
        }
        let schema_version = object
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| "Launcher shortcuts file has no supported schema version.".to_string())?;
        if schema_version > LAUNCHER_SHORTCUT_SCHEMA_VERSION {
            return Err(format!(
                "Launcher shortcuts use newer schema {schema_version}."
            ));
        }
        let entries = object
            .get("shortcuts")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| "Launcher shortcuts file has no shortcut list.".to_string())?;

        // A malformed entry should not hide otherwise valid shortcuts. The list is bounded
        // before validation so a hostile file cannot make search or rendering unbounded.
        let mut loaded = Self {
            schema_version: LAUNCHER_SHORTCUT_SCHEMA_VERSION,
            shortcuts: Vec::with_capacity(entries.len().min(MAX_LAUNCHER_SHORTCUTS)),
        };
        for entry in entries.iter().take(MAX_LAUNCHER_SHORTCUTS) {
            let Ok(shortcut) = serde_json::from_value::<LauncherShortcut>(entry.clone()) else {
                continue;
            };
            if loaded.insert_existing(shortcut).is_ok() {
                // Keep valid records and ignore only the malformed record.
            }
        }
        Ok(loaded)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::settings::write_json_atomic(path, self)
    }

    pub fn add(
        &mut self,
        title: &str,
        kind: LauncherShortcutKind,
        target: &str,
    ) -> Result<String, String> {
        if self.shortcuts.len() >= MAX_LAUNCHER_SHORTCUTS {
            return Err(format!(
                "Launcher shortcuts are limited to {MAX_LAUNCHER_SHORTCUTS}."
            ));
        }
        let id = self.next_id();
        let shortcut = validate_shortcut(id.clone(), title, kind, target)?;
        self.shortcuts.push(shortcut);
        Ok(id)
    }

    pub fn update(
        &mut self,
        id: &str,
        title: &str,
        kind: LauncherShortcutKind,
        target: &str,
    ) -> Result<(), String> {
        let index = self
            .shortcuts
            .iter()
            .position(|shortcut| shortcut.id == id)
            .ok_or_else(|| "The selected launcher shortcut no longer exists.".to_string())?;
        let favorite = self.shortcuts[index].favorite;
        let mut updated = validate_shortcut(id.to_string(), title, kind, target)?;
        updated.favorite = favorite;
        self.shortcuts[index] = updated;
        Ok(())
    }

    pub fn toggle_favorite(&mut self, id: &str) -> Result<bool, String> {
        let shortcut = self
            .shortcuts
            .iter_mut()
            .find(|shortcut| shortcut.id == id)
            .ok_or_else(|| "The selected launcher shortcut no longer exists.".to_string())?;
        shortcut.favorite = !shortcut.favorite;
        Ok(shortcut.favorite)
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.shortcuts.len();
        self.shortcuts.retain(|shortcut| shortcut.id != id);
        self.shortcuts.len() != before
    }

    pub fn find(&self, id: &str) -> Option<&LauncherShortcut> {
        self.shortcuts.iter().find(|shortcut| shortcut.id == id)
    }

    pub fn filtered(&self, query: &str) -> Vec<&LauncherShortcut> {
        let terms = query
            .split_whitespace()
            .map(|term| term.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let mut matches = self
            .shortcuts
            .iter()
            .filter(|shortcut| {
                let haystack = format!(
                    "custom shortcut {} {} {} {}",
                    shortcut.title,
                    shortcut.target,
                    shortcut.kind.label(),
                    shortcut.id
                )
                .to_ascii_lowercase();
                terms.iter().all(|term| haystack.contains(term))
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|shortcut| !shortcut.favorite);
        matches
    }

    fn insert_existing(&mut self, shortcut: LauncherShortcut) -> Result<(), String> {
        if self.shortcuts.iter().any(|item| item.id == shortcut.id) {
            return Err("Duplicate launcher shortcut id.".to_string());
        }
        if self.shortcuts.len() >= MAX_LAUNCHER_SHORTCUTS {
            return Err("Launcher shortcut limit reached.".to_string());
        }
        let id = validate_id(&shortcut.id)?;
        let favorite = shortcut.favorite;
        let mut validated = validate_shortcut(id, &shortcut.title, shortcut.kind, &shortcut.target)?;
        validated.favorite = favorite;
        self.shortcuts.push(validated);
        Ok(())
    }

    fn next_id(&self) -> String {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let prefix = format!("shortcut-{}-{stamp}", std::process::id());
        if !self.shortcuts.iter().any(|item| item.id == prefix) {
            return prefix;
        }
        for suffix in 1..=MAX_LAUNCHER_SHORTCUTS {
            let candidate = format!("{prefix}-{suffix}");
            if !self.shortcuts.iter().any(|item| item.id == candidate) {
                return candidate;
            }
        }
        // The collection is bounded and this branch is unreachable in practice, but keep an
        // ID that still passes validation if a clock is moved backwards repeatedly.
        format!("shortcut-{}", self.shortcuts.len())
    }
}

fn validate_id(id: &str) -> Result<String, String> {
    if id.is_empty()
        || id.chars().count() > 64
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err("Launcher shortcut id is invalid.".to_string());
    }
    Ok(id.to_string())
}

fn validate_shortcut(
    id: String,
    title: &str,
    kind: LauncherShortcutKind,
    target: &str,
) -> Result<LauncherShortcut, String> {
    let id = validate_id(&id)?;
    let title = title.trim();
    if title.is_empty()
        || title.chars().count() > MAX_SHORTCUT_TITLE_CHARS
        || title.chars().any(char::is_control)
    {
        return Err(format!(
            "Shortcut name must be 1–{MAX_SHORTCUT_TITLE_CHARS} characters without control characters."
        ));
    }
    let target = target.trim();
    if target.is_empty()
        || target.chars().count() > MAX_SHORTCUT_TARGET_CHARS
        || target.chars().any(char::is_control)
    {
        return Err(format!(
            "Shortcut target must be 1–{MAX_SHORTCUT_TARGET_CHARS} characters without control characters."
        ));
    }
    if matches!(kind, LauncherShortcutKind::Url) {
        validate_http_url(target)?;
    }
    Ok(LauncherShortcut {
        id,
        title: title.to_string(),
        target: target.to_string(),
        kind,
        favorite: false,
    })
}

fn validate_http_url(url: &str) -> Result<(), String> {
    let Some((scheme, remainder)) = url.split_once("://") else {
        return Err("URLs must use HTTP or HTTPS.".to_string());
    };
    let authority = remainder.split(['/', '?', '#']).next().unwrap_or_default();
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
        || authority.is_empty()
        || authority.contains('@')
        || authority.chars().any(char::is_whitespace)
    {
        return Err("Enter a valid HTTP or HTTPS URL without embedded credentials.".to_string());
    }
    Ok(())
}

pub fn custom_row(shortcut: &LauncherShortcut) -> String {
    // The row is an opaque action token, not the display text. Keep the target out of it so a
    // long path or URL is not duplicated in every Slint model entry.
    format!("user:{}|{}", shortcut.id, shortcut.title)
}

pub fn custom_id_from_row(value: &str) -> Option<&str> {
    id_from_row(value).and_then(|id| id.strip_prefix("user:"))
}

pub fn custom_icon_path() -> &'static str {
    "M 4 4 L 20 4 L 20 20 L 4 20 Z M 8 8 L 16 8 L 16 16 L 8 16 Z M 10 12 L 14 12"
}

pub fn filtered_lab_services<'a>(
    services: &'a [crate::lab::LabService],
    query: &str,
) -> Vec<&'a crate::lab::LabService> {
    let terms = query
        .split_whitespace()
        .map(|term| term.to_ascii_lowercase())
        .collect::<Vec<_>>();
    services
        .iter()
        .filter(|service| {
            let haystack = format!(
                "home lab {} {} {} {} {}",
                service.name, service.category, service.description, service.id, service.url
            )
            .to_ascii_lowercase();
            terms.iter().all(|term| haystack.contains(term))
        })
        .collect()
}

pub fn lab_service_row(service: &crate::lab::LabService) -> String {
    // Keep the row as an opaque ID token; the URL stays in the loaded configuration and is not
    // duplicated into the UI action model.
    format!("lab:{}|{}", service.id, service.name)
}

pub fn lab_service_id_from_row(value: &str) -> Option<&str> {
    id_from_row(value).and_then(|id| id.strip_prefix("lab:"))
}

pub fn lab_icon_path() -> &'static str {
    "M 3 6 H 21 V 18 H 3 Z M 7 10 H 17 M 7 14 H 13"
}

pub fn filtered_notes<'a>(
    notes: &'a [crate::notes::Note],
    query: &str,
) -> Vec<(usize, &'a crate::notes::Note)> {
    let terms = query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .collect::<Vec<_>>();
    if terms.is_empty() {
        return Vec::new();
    }
    notes
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            let title = crate::notes::display_title(note).to_lowercase();
            terms.iter().all(|term| title.contains(term))
        })
        .collect()
}

pub fn note_row(index: usize, note: &crate::notes::Note) -> String {
    format!("note:{index}|{}", crate::notes::display_title(note))
}

pub fn note_index_from_row(value: &str) -> Option<usize> {
    id_from_row(value)
        .and_then(|id| id.strip_prefix("note:"))
        .and_then(|index| index.parse::<usize>().ok())
}

pub fn note_icon_path() -> &'static str {
    "M 5 3 H 19 V 21 H 5 Z M 8 7 H 16 M 8 11 H 16 M 8 15 H 13"
}

pub fn items() -> &'static [UtilityItem] {
    &ITEMS
}

pub fn filtered_items(query: &str, group: &str) -> Vec<UtilityItem> {
    let terms = query
        .split_whitespace()
        .map(|term| term.to_ascii_lowercase())
        .collect::<Vec<_>>();
    ITEMS
        .iter()
        .filter(|item| group.is_empty() || item.group == group)
        .filter(|item| {
            let haystack = format!(
                "{} {} {} {}",
                item.group, item.title, item.description, item.id
            )
            .to_ascii_lowercase();
            terms.iter().all(|term| haystack.contains(term))
        })
        .copied()
        .collect()
}

pub fn rows(query: &str) -> Vec<String> {
    filtered_items(query, "").iter().map(row).collect()
}

pub fn row(item: &UtilityItem) -> String {
    format!("{}|{} · {}", item.id, item.title, item.description)
}

pub fn icon_path(id: &str) -> &'static str {
    match id {
        "settings" => {
            "M 12 3 L 14 4 L 16 3 L 18 5 L 17 7 L 20 8 L 20 11 L 18 12 L 20 14 L 18 17 L 16 16 L 14 20 L 11 20 L 10 17 L 7 18 L 5 16 L 6 14 L 3 12 L 4 9 L 6 8 L 5 6 L 8 4 L 10 5 Z M 12 8 A 4 4 0 1 0 12.01 8"
        }
        "display" => "M 3 4 L 21 4 L 21 17 L 3 17 Z M 8 21 L 16 21 M 12 17 L 12 21",
        "sound" => {
            "M 3 10 L 7 10 L 12 6 L 12 18 L 7 14 L 3 14 Z M 16 9 C 18 10 18 14 16 15 M 18 6 C 22 9 22 15 18 18"
        }
        "network" => {
            "M 4 7 L 12 4 L 20 8 M 4 17 L 12 20 L 20 16 M 4 7 L 4 17 M 20 8 L 20 16 M 12 4 L 12 20"
        }
        "bluetooth" => "M 12 3 L 18 8 L 12 12 L 18 16 L 12 21 L 12 3 M 6 7 L 18 17 M 6 17 L 18 7",
        "power" => "M 12 3 L 12 12 M 7 5 A 9 9 0 1 0 17 5",
        "taskmgr" => {
            "M 4 19 L 4 5 L 9 5 L 9 19 Z M 12 19 L 12 10 L 17 10 L 17 19 Z M 20 19 L 20 3 L 20 19"
        }
        "warp" | "terminal" => "M 3 4 L 21 4 L 21 20 L 3 20 Z M 7 9 L 10 12 L 7 15 M 12 15 L 17 15",
        "codex" => "M 12 2 L 14 9 L 21 12 L 14 15 L 12 22 L 10 15 L 3 12 L 10 9 Z",
        "desktop" | "explorer" | "downloads" | "games" | "workspace_downloads" => {
            "M 2 6 L 9 6 L 11 8 L 22 8 L 22 19 L 2 19 Z"
        }
        "calculator" => {
            "M 5 3 L 19 3 L 19 21 L 5 21 Z M 8 6 L 16 6 L 16 9 L 8 9 Z M 8 12 L 10 12 L 10 14 L 8 14 Z M 12 12 L 14 12 L 14 14 L 12 14 Z M 16 12 L 18 12 L 18 14 L 16 14 Z M 8 16 L 10 16 L 10 18 L 8 18 Z M 12 16 L 14 16 L 14 18 L 12 18 Z M 16 16 L 18 16 L 18 18 L 16 18 Z"
        }
        "capture" => {
            "M 12 3 L 12 9 M 12 15 L 12 21 M 3 12 L 9 12 M 15 12 L 21 12 M 6 6 L 9 9 M 15 15 L 18 18 M 18 6 L 15 9 M 9 15 L 6 18"
        }
        "documents" | "notepad" | "notepad_plus_plus" => {
            "M 6 3 L 16 3 L 20 7 L 20 21 L 6 21 Z M 16 3 L 16 7 L 20 7 M 9 12 L 17 12 M 9 16 L 17 16"
        }
        "pictures" => {
            "M 3 4 L 21 4 L 21 20 L 3 20 Z M 6 16 L 10 12 L 13 15 L 16 11 L 20 16 M 8 8 A 1.5 1.5 0 1 0 8.01 8"
        }
        "home" => {
            "M 3 11 L 12 4 L 21 11 M 6 10 L 6 20 L 18 20 L 18 10 M 10 20 L 10 14 L 14 14 L 14 20"
        }
        _ => "M 4 4 L 20 4 L 20 20 L 4 20 Z M 8 8 L 16 16 M 16 8 L 8 16",
    }
}

pub fn id_from_row(value: &str) -> Option<&str> {
    value.split_once('|').map(|(id, _)| id)
}

pub fn launch_from_row(value: &str) -> Result<String, String> {
    let id = id_from_row(value).ok_or_else(|| "Utility row is malformed".to_string())?;
    launch(id)
}

pub fn system_info_text() -> String {
    let computer = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-computer".to_string());
    let (operating_system, memory, uptime) = system_details();
    format!(
        "Darkboard Rust\nComputer: {computer}\n{operating_system}\n{memory}\nUptime: {uptime}\nConfiguration: {}",
        crate::settings::settings_path().display()
    )
}

#[cfg(all(windows, feature = "home-platform"))]
fn system_details() -> (String, String, String) {
    use std::{mem::size_of, time::Duration};
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount64, GetVersionExW, GlobalMemoryStatusEx, MEMORYSTATUSEX, OSVERSIONINFOW,
    };

    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..OSVERSIONINFOW::default()
    };
    let operating_system = if unsafe { GetVersionExW(&mut version) } != 0 {
        format!(
            "Windows {}.{} build {}",
            version.dwMajorVersion, version.dwMinorVersion, version.dwBuildNumber
        )
    } else {
        "Windows version unavailable".to_string()
    };

    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..MEMORYSTATUSEX::default()
    };
    let memory = if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        format!("{} physical RAM", format_size(status.ullTotalPhys))
    } else {
        "Physical RAM unavailable".to_string()
    };
    let uptime = format_duration(Duration::from_millis(unsafe { GetTickCount64() }));
    (operating_system, memory, uptime)
}

#[cfg(not(all(windows, feature = "home-platform")))]
fn system_details() -> (String, String, String) {
    (
        "Operating system details unavailable".to_string(),
        "Physical RAM unavailable".to_string(),
        "unavailable".to_string(),
    )
}

fn format_size(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_duration(duration: std::time::Duration) -> String {
    let minutes = duration.as_secs() / 60;
    let days = minutes / (24 * 60);
    let hours = (minutes / 60) % 24;
    let minutes = minutes % 60;
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

pub fn copy_system_info() -> Result<String, String> {
    copy_text(&system_info_text()).map(|_| "System information copied to the clipboard".to_string())
}

pub fn copy_text(value: &str) -> Result<String, String> {
    #[cfg(windows)]
    {
        let mut child = Command::new("clip.exe")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|error| format!("Could not start clipboard helper: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(value.as_bytes())
                .map_err(|error| format!("Could not write clipboard text: {error}"))?;
        }
        child
            .wait()
            .map_err(|error| format!("Clipboard helper failed: {error}"))?;
        Ok("Text copied to the clipboard".to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = value;
        Err("Copying text requires Windows".to_string())
    }
}

/// Open an HTTPS URL through the native Windows handler.
///
/// Codex sign-in is available with `codex-live`, which intentionally does not
/// enable the full Utilities catalog. Keep this tiny launcher behind either
/// platform feature so the optional adapter does not gain unrelated runtime
/// dependencies.
#[cfg(all(windows, any(feature = "home-platform", feature = "window-platform")))]
pub fn open_external_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    if !url.starts_with("https://") || url.chars().count() > 2_048 {
        return Err("Only bounded HTTPS URLs can be opened".to_string());
    }
    launch_uri(url, "Codex sign-in")
}

#[cfg(all(windows, any(feature = "home-platform", feature = "window-platform")))]
pub fn open_youtube_video(video_id: &str) -> Result<String, String> {
    let video_id = video_id.trim();
    if video_id.len() != 11
        || !video_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err("The YouTube video ID is invalid".to_string());
    }
    let url = format!("https://www.youtube.com/watch?v={video_id}");
    launch_uri(&url, "YouTube video")
}

#[cfg(all(windows, any(feature = "home-platform", feature = "window-platform")))]
pub fn open_lab_service_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    let Some((scheme, remainder)) = url.split_once("://") else {
        return Err("Service link must use HTTP or HTTPS".to_string());
    };
    let authority = remainder.split(['/', '?', '#']).next().unwrap_or_default();
    if url.chars().count() > 2_048
        || !matches!(scheme, "http" | "https")
        || authority.is_empty()
        || authority.contains('@')
        || authority.chars().any(char::is_whitespace)
        || url.chars().any(char::is_control)
    {
        return Err("Invalid or unsupported Home Lab URL".to_string());
    }
    launch_uri(url, "Home Lab service")
}

#[cfg(not(all(windows, any(feature = "home-platform", feature = "window-platform"))))]
pub fn open_external_url(_url: &str) -> Result<String, String> {
    Err("Opening external URLs requires the Windows platform feature".to_string())
}

#[cfg(not(all(windows, any(feature = "home-platform", feature = "window-platform"))))]
pub fn open_youtube_video(_video_id: &str) -> Result<String, String> {
    Err("Opening YouTube videos requires the Windows platform feature".to_string())
}

#[cfg(not(all(windows, any(feature = "home-platform", feature = "window-platform"))))]
pub fn open_lab_service_url(_url: &str) -> Result<String, String> {
    Err("Opening Home Lab links requires the Windows platform feature".to_string())
}

pub fn launch(id: &str) -> Result<String, String> {
    let item = ITEMS
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| format!("Unknown utility: {id}"))?;
    #[cfg(all(windows, feature = "home-platform"))]
    {
        match item.kind {
            UtilityKind::Settings(uri) => launch_uri(uri, item.title),
            UtilityKind::ScreenCapture => launch_uri("ms-screenclip:", item.title),
            UtilityKind::Executable(program) => spawn(program, None, item.title),
            UtilityKind::SingleInstanceExecutable {
                process_name,
                program,
            } => launch_single_instance(process_name, program, item.title),
            UtilityKind::WindowsApp(app_id) => launch_windows_app(app_id, item.title),
            UtilityKind::Folder(folder) => spawn_folder(folder, item.title),
        }
    }
    #[cfg(not(all(windows, feature = "home-platform")))]
    {
        let _ = item;
        Err("Utility actions require the Windows home-platform feature".to_string())
    }
}

pub fn launch_custom(shortcut: &LauncherShortcut) -> Result<String, String> {
    let shortcut = validate_shortcut(
        shortcut.id.clone(),
        &shortcut.title,
        shortcut.kind,
        &shortcut.target,
    )?;
    #[cfg(all(windows, feature = "home-platform"))]
    {
        match shortcut.kind {
            LauncherShortcutKind::Application => {
                spawn(&shortcut.target, None, &shortcut.title)
            }
            LauncherShortcutKind::Folder => {
                if !Path::new(&shortcut.target).is_dir() {
                    return Err(format!(
                        "Folder not found for {}: {}",
                        shortcut.title, shortcut.target
                    ));
                }
                spawn("explorer.exe", Some(&shortcut.target), &shortcut.title)
            }
            LauncherShortcutKind::Url => launch_uri(&shortcut.target, &shortcut.title),
        }
    }
    #[cfg(not(all(windows, feature = "home-platform")))]
    {
        let _ = shortcut;
        Err("Custom launcher actions require the Windows home-platform feature".to_string())
    }
}

#[cfg(all(windows, feature = "home-platform"))]
fn launch_windows_app(app_id: &str, title: &str) -> Result<String, String> {
    let target = format!("shell:AppsFolder\\{app_id}");
    launch_uri(&target, title)
}

#[cfg(all(windows, feature = "home-platform"))]
fn launch_single_instance(
    process_name: &str,
    program: &str,
    title: &str,
) -> Result<String, String> {
    let process_ids = process_ids_by_name(process_name)?;
    if !process_ids.is_empty() {
        if let Some(window) = find_visible_process_window(&process_ids) {
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    BringWindowToTop, SetForegroundWindow, ShowWindow, SW_RESTORE,
                };
                ShowWindow(window, SW_RESTORE);
                BringWindowToTop(window);
                SetForegroundWindow(window);
            }
            return Ok(format!("Activated {title}"));
        }
        return Err(format!(
            "{title} is already running, but its existing window could not be activated"
        ));
    }
    let program = resolve_program(program);
    spawn(&program, None, title)
}

#[cfg(all(windows, feature = "home-platform"))]
fn resolve_program(program: &str) -> String {
    let mut candidates = Vec::new();
    if program.eq_ignore_ascii_case("warp.exe") {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local_app_data)
                    .join("Programs")
                    .join("Warp")
                    .join("warp.exe"),
            );
        }
    } else {
        let relative = if program.eq_ignore_ascii_case("brave.exe") {
            Some(PathBuf::from("BraveSoftware\\Brave-Browser\\Application\\brave.exe"))
        } else if program.eq_ignore_ascii_case("firefox.exe") {
            Some(PathBuf::from("Mozilla Firefox\\firefox.exe"))
        } else if program.eq_ignore_ascii_case("iexplore.exe") {
            Some(PathBuf::from("Internet Explorer\\iexplore.exe"))
        } else if program.eq_ignore_ascii_case("chrome.exe") {
            Some(PathBuf::from("Google\\Chrome\\Application\\chrome.exe"))
        } else {
            None
        };
        if let Some(relative) = relative {
            for root in ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"] {
                if let Some(root) = std::env::var_os(root) {
                    candidates.push(PathBuf::from(root).join(&relative));
                }
            }
        }
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .map_or_else(|| program.to_string(), |path| path.to_string_lossy().into_owned())
}

#[cfg(all(windows, feature = "home-platform"))]
fn process_ids_by_name(process_name: &str) -> Result<Vec<u32>, String> {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err("Could not inspect running processes".to_string());
    }
    let mut result = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };
    let mut found = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while found {
        let end = entry
            .szExeFile
            .iter()
            .position(|character| *character == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if name.eq_ignore_ascii_case(process_name) {
            result.push(entry.th32ProcessID);
        }
        found = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe {
        CloseHandle(snapshot);
    }
    Ok(result)
}

#[cfg(all(windows, feature = "home-platform"))]
fn find_visible_process_window(
    process_ids: &[u32],
) -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM},
        UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible},
    };

    struct Search {
        process_ids: Vec<u32>,
        window: Option<HWND>,
    }

    unsafe extern "system" fn collect_window(hwnd: HWND, data: LPARAM) -> i32 {
        let search = unsafe { &mut *(data as *mut Search) };
        let mut process_id = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut process_id);
        }
        if unsafe { IsWindowVisible(hwnd) } != 0 && search.process_ids.contains(&process_id) {
            search.window = Some(hwnd);
            0
        } else {
            1
        }
    }

    let mut search = Search {
        process_ids: process_ids.to_vec(),
        window: None,
    };
    unsafe {
        EnumWindows(Some(collect_window), &mut search as *mut Search as LPARAM);
    }
    search.window
}

#[cfg(all(windows, feature = "home-platform"))]
fn spawn(program: &str, argument: Option<&str>, title: &str) -> Result<String, String> {
    let is_script = program.ends_with(".cmd") || program.ends_with(".bat");
    let mut command = if is_script {
        let mut command = Command::new("cmd.exe");
        command.args(["/C", program]);
        command
    } else {
        Command::new(program)
    };
    if let Some(argument) = argument {
        command.arg(argument);
    }
    command
        .spawn()
        .map(|_| format!("Opened {title}"))
        .map_err(|error| format!("Could not open {title}: {error}"))
}

pub fn search_url(template: &str, query: &str) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("Enter a search query first".to_string());
    }
    if query.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(format!(
            "Search queries are limited to {MAX_SEARCH_QUERY_CHARS} characters"
        ));
    }
    if query.chars().any(char::is_control) {
        return Err("Search queries cannot contain control characters".to_string());
    }
    let template = if template.trim().is_empty() {
        crate::settings::DEFAULT_SEARCH_URL
    } else if crate::settings::search_url_is_valid(template) {
        template.trim()
    } else {
        return Err("Search URL must be HTTP(S) and end with {query}, ?, &, or =".to_string());
    };
    // Preserve the user's search syntax. Do not force every query into an
    // exact-phrase search: SearXNG and other endpoints may interpret quotes
    // differently, and normal searches should remain broad by default.
    let encoded = percent_encode_query(query);
    if template.contains("{query}") {
        Ok(template.replace("{query}", &encoded))
    } else {
        Ok(format!("{template}{encoded}"))
    }
}

pub fn brave_search_url(query: &str) -> Result<String, String> {
    search_url(crate::settings::DEFAULT_SEARCH_URL, query)
}

#[cfg(all(windows, feature = "home-platform"))]
pub fn open_search(query: &str, browser: &str, template: &str) -> Result<String, String> {
    let url = search_url(template, query)?;
    let browser = crate::settings::sanitize_search_browser(browser);
    let (program, title) = match browser {
        "brave" => ("brave.exe", "Brave search"),
        "firefox" => ("firefox.exe", "Firefox search"),
        "internet-explorer" => ("iexplore.exe", "Internet Explorer search"),
        "chrome" => ("chrome.exe", "Chrome search"),
        _ => ("brave.exe", "Brave search"),
    };
    let program = resolve_program(program);
    spawn(&program, Some(&url), title)
}

#[cfg(not(all(windows, feature = "home-platform")))]
pub fn open_search(query: &str, browser: &str, template: &str) -> Result<String, String> {
    let _ = (browser, search_url(template, query)?);
    Err("Browser search requires the Windows home-platform feature".to_string())
}

#[cfg(all(windows, feature = "home-platform"))]
pub fn open_brave_search(query: &str) -> Result<String, String> {
    open_search(
        query,
        crate::settings::DEFAULT_SEARCH_BROWSER,
        crate::settings::DEFAULT_SEARCH_URL,
    )
}

#[cfg(not(all(windows, feature = "home-platform")))]
pub fn open_brave_search(query: &str) -> Result<String, String> {
    let _ = brave_search_url(query)?;
    Err("Brave search requires the Windows home-platform feature".to_string())
}

fn percent_encode_query(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(char::from(b"0123456789ABCDEF"[(byte >> 4) as usize]));
            encoded.push(char::from(b"0123456789ABCDEF"[(byte & 0x0F) as usize]));
        }
    }
    encoded
}

#[cfg(all(windows, feature = "home-platform"))]
fn spawn_folder(folder: FolderKind, title: &str) -> Result<String, String> {
    let target = match folder {
        FolderKind::Downloads => "shell:Downloads".to_string(),
        FolderKind::Documents => "shell:Personal".to_string(),
        FolderKind::Desktop => "shell:Desktop".to_string(),
        FolderKind::Pictures => "shell:My Pictures".to_string(),
        FolderKind::Home => std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string()),
        FolderKind::WorkspaceDownloads => {
            let workspace_downloads = PathBuf::from(r"D:\Downloads");
            if workspace_downloads.is_dir() {
                workspace_downloads.to_string_lossy().into_owned()
            } else {
                "shell:Downloads".to_string()
            }
        },
        FolderKind::Games => {
            let games = PathBuf::from(r"D:\Games");
            if games.is_dir() {
                games.to_string_lossy().into_owned()
            } else {
                let user_games = std::env::var_os("USERPROFILE")
                    .map(PathBuf::from)
                    .map(|path| path.join("Games"));
                user_games
                    .filter(|path| path.is_dir())
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "shell:Games".to_string())
            }
        },
        FolderKind::DarkboardConfig => {
            let path = crate::settings::settings_path();
            let parent = path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            std::fs::create_dir_all(&parent)
                .map_err(|error| format!("Could not prepare Darkboard config path: {error}"))?;
            parent.to_string_lossy().into_owned()
        }
    };
    spawn("explorer.exe", Some(&target), title)
}

#[cfg(all(windows, any(feature = "home-platform", feature = "window-platform")))]
fn launch_uri(uri: &str, title: &str) -> Result<String, String> {
    use std::ptr::null;
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    };
    let operation = wide("open");
    let target = wide(uri);
    // SAFETY: all UTF-16 buffers are NUL-terminated and live through the call;
    // ShellExecuteW does not retain the pointers after returning.
    let result = unsafe {
        ShellExecuteW(
            0 as HWND,
            operation.as_ptr(),
            target.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as usize) <= 32 {
        Err(format!("Could not open {title} ({uri})"))
    } else {
        Ok(format!("Opened {title}"))
    }
}

#[cfg(all(windows, any(feature = "home-platform", feature = "window-platform")))]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        brave_search_url, custom_id_from_row, custom_row, filtered_lab_services, id_from_row,
        items, filtered_notes, lab_service_id_from_row, lab_service_row, note_index_from_row,
        note_row, search_url,
        rows, LauncherShortcutKind, LauncherShortcuts, LAUNCHER_SHORTCUT_SCHEMA_VERSION,
        MAX_LAUNCHER_SHORTCUTS,
    };
    use crate::{lab::LabService, notes::Note};
    use std::{fs, path::PathBuf, time::{SystemTime, UNIX_EPOCH}};

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "darkboard-launcher-test-{name}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    }

    #[test]
    fn catalog_is_complete_and_stable() {
        assert_eq!(items().len(), 23);
        assert_eq!(items().first().map(|item| item.id), Some("settings"));
        assert_eq!(
            items().last().map(|item| item.id),
            Some("workspace_downloads")
        );
        for id in ["taskmgr", "warp", "codex", "downloads", "games", "notepad_plus_plus"] {
            assert!(items().iter().any(|item| item.id == id), "missing {id}");
        }
    }

    #[test]
    fn search_matches_title_description_and_group() {
        assert_eq!(rows("screen capture").len(), 1);
        assert_eq!(rows("workspace").len(), 8);
        assert_eq!(rows("not-a-real-tool").len(), 0);
    }

    #[test]
    fn search_url_preserves_syntax_and_encodes_query() {
        assert_eq!(
            brave_search_url("when does water boil").unwrap(),
            "https://duckduckgo.com/?q=when%20does%20water%20boil"
        );
        assert_eq!(
            brave_search_url("\"already quoted\"").unwrap(),
            "https://duckduckgo.com/?q=%22already%20quoted%22"
        );
        assert_eq!(
            brave_search_url("café & tea").unwrap(),
            "https://duckduckgo.com/?q=caf%C3%A9%20%26%20tea"
        );
        assert!(brave_search_url(" ").is_err());
        assert_eq!(
            search_url("https://example.com/search?query={query}", "rust & slint").unwrap(),
            "https://example.com/search?query=rust%20%26%20slint"
        );
        assert_eq!(
            search_url("https://example.com/search?q=", "rust").unwrap(),
            "https://example.com/search?q=rust"
        );
        assert!(search_url("file:///tmp/search?q={query}", "rust").is_err());
    }

    #[test]
    fn rows_keep_a_safe_action_id() {
        let row = rows("terminal").pop().unwrap();
        assert_eq!(id_from_row(&row), Some("terminal"));
        assert!(id_from_row("malformed").is_none());
    }

    #[test]
    fn custom_shortcuts_validate_search_and_round_trip() {
        let mut shortcuts = LauncherShortcuts {
            schema_version: LAUNCHER_SHORTCUT_SCHEMA_VERSION,
            ..LauncherShortcuts::default()
        };
        let id = shortcuts
            .add("Docs", LauncherShortcutKind::Folder, r"C:\Docs")
            .unwrap();
        assert_eq!(shortcuts.filtered("docs").len(), 1);
        let row = custom_row(shortcuts.find(&id).unwrap());
        assert_eq!(custom_id_from_row(&row), Some(id.as_str()));

        let path = temp_path("round-trip");
        shortcuts.save(&path).unwrap();
        let loaded = LauncherShortcuts::load(&path).unwrap();
        assert_eq!(loaded.shortcuts, shortcuts.shortcuts);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn favorite_shortcuts_toggle_persist_and_sort_first() {
        let mut shortcuts = LauncherShortcuts::default();
        let first = shortcuts
            .add("First", LauncherShortcutKind::Application, "first.exe")
            .unwrap();
        let second = shortcuts
            .add("Second", LauncherShortcutKind::Application, "second.exe")
            .unwrap();
        assert!(!shortcuts.find(&first).unwrap().favorite);
        assert!(shortcuts.toggle_favorite(&second).unwrap());
        assert_eq!(shortcuts.filtered("")[0].id, second);
        assert!(!shortcuts.toggle_favorite(&second).unwrap());
        assert_eq!(shortcuts.filtered("")[0].id, first);

        let path = temp_path("favorite-round-trip");
        shortcuts.toggle_favorite(&first).unwrap();
        shortcuts.save(&path).unwrap();
        let loaded = LauncherShortcuts::load(&path).unwrap();
        assert!(loaded.find(&first).unwrap().favorite);
        assert!(!loaded.find(&second).unwrap().favorite);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn legacy_shortcuts_default_favorite_to_false() {
        let path = temp_path("legacy-favorite");
        fs::write(
            &path,
            r#"{
                "schema_version": 1,
                "shortcuts": [
                    {"id":"legacy","title":"Legacy","target":"app.exe","kind":"application"}
                ]
            }"#,
        )
        .unwrap();
        let loaded = LauncherShortcuts::load(&path).unwrap();
        assert!(!loaded.shortcuts[0].favorite);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn custom_shortcuts_reject_dangerous_urls_and_bound_records() {
        let mut shortcuts = LauncherShortcuts::default();
        assert!(shortcuts
            .add("Bad", LauncherShortcutKind::Url, "file:///secret")
            .is_err());
        assert!(shortcuts
            .add("", LauncherShortcutKind::Application, "app.exe")
            .is_err());
        for index in 0..MAX_LAUNCHER_SHORTCUTS {
            shortcuts
                .add(
                    &format!("App {index}"),
                    LauncherShortcutKind::Application,
                    "app.exe",
                )
                .unwrap();
        }
        assert!(shortcuts
            .add("Overflow", LauncherShortcutKind::Application, "app.exe")
            .is_err());
    }

    #[test]
    fn corrupt_entries_do_not_hide_valid_shortcuts() {
        let path = temp_path("partial");
        fs::write(
            &path,
            r#"{
                "schema_version": 1,
                "shortcuts": [
                    {"id":"good","title":"Good","target":"app.exe","kind":"application"},
                    {"id":"bad","title":"","target":"","kind":"application"}
                ]
            }"#,
        )
        .unwrap();
        let loaded = LauncherShortcuts::load(&path).unwrap();
        assert_eq!(loaded.shortcuts.len(), 1);
        assert_eq!(loaded.shortcuts[0].id, "good");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn corrupt_file_returns_error_without_overwriting() {
        let path = temp_path("corrupt");
        fs::write(&path, b"not-json").unwrap();
        assert!(LauncherShortcuts::load(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not-json");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn launcher_search_includes_loaded_home_lab_service_names_only_when_matching() {
        let services = vec![
            LabService::new("ha", "Home Assistant", "http://192.0.2.20:8123"),
            LabService::new("internal", "Docker Host", ""),
        ];
        assert!(filtered_lab_services(&services, "").len() == services.len());
        let matches = filtered_lab_services(&services, "home assistant");
        assert_eq!(matches.len(), 1);
        let row = lab_service_row(matches[0]);
        assert_eq!(lab_service_id_from_row(&row), Some("ha"));
        assert!(filtered_lab_services(&services, "not configured").is_empty());
    }

    #[test]
    fn launcher_note_search_is_title_only_and_keeps_index_token_bounded() {
        let notes = vec![
            Note {
                title: "Project Plan".into(),
                body: "secret-token-only-in-body".into(),
                modified_unix_ms: 1,
                pinned: false,
            },
            Note {
                title: "Shopping".into(),
                body: "Project Plan is mentioned here".into(),
                modified_unix_ms: 2,
                pinned: false,
            },
        ];
        assert!(filtered_notes(&notes, "").is_empty());
        assert_eq!(filtered_notes(&notes, "project plan").len(), 1);
        assert!(filtered_notes(&notes, "secret-token").is_empty());
        let row = note_row(0, &notes[0]);
        assert_eq!(note_index_from_row(&row), Some(0));
    }
}
