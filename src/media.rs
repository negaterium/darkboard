//! Platform-neutral media state, selection, and bounded listening history.
//!
//! The native provider is intentionally a separate phase. This module owns the
//! contracts that the UI and a future GSMTC worker can share without bringing
//! COM/WinRT types onto the UI thread.

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const HISTORY_LIMIT: usize = 10;
const HISTORY_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PlaybackStatus {
    #[default]
    Unknown,
    Closed,
    Stopped,
    Playing,
    Paused,
    Changing,
}

impl PlaybackStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Closed => "closed",
            Self::Stopped => "stopped",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Changing => "changing",
        }
    }

    pub fn is_playing(self) -> bool {
        matches!(self, Self::Playing)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RepeatMode {
    #[default]
    None,
    List,
    Track,
}

impl RepeatMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "repeat off",
            Self::List => "repeat all",
            Self::Track => "repeat track",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::None => Self::List,
            Self::List => Self::Track,
            Self::Track => Self::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MediaCapabilities {
    pub can_play: bool,
    pub can_pause: bool,
    pub can_toggle_play_pause: bool,
    pub can_previous: bool,
    pub can_next: bool,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub can_seek: bool,
}

impl MediaCapabilities {
    pub fn can_play_pause(self) -> bool {
        self.can_play || self.can_pause || self.can_toggle_play_pause
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaArtwork {
    pub width: u32,
    pub height: u32,
    pub rgba8: Arc<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaSessionSnapshot {
    pub session_id: String,
    pub app_id: String,
    pub source: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub status: PlaybackStatus,
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub playback_rate: f64,
    pub capabilities: MediaCapabilities,
    pub shuffle_enabled: bool,
    pub repeat_mode: RepeatMode,
    pub is_current: bool,
    /// Bounded encoded artwork for the selected session. Native providers
    /// populate this only for the selected session; it never crosses into the
    /// platform-neutral history model or gets persisted. The `Arc` keeps
    /// unchanged artwork cheap to carry through repeated snapshots.
    pub artwork_bytes: Option<Arc<Vec<u8>>>,
    /// Bounded decoded RGBA artwork prepared by the native worker. UI consumers
    /// can construct a Slint image without decoding on the event-loop thread.
    pub artwork_rgba: Option<Arc<MediaArtwork>>,
    /// Changes when the provider refreshes the encoded artwork, including a
    /// same-track metadata notification. UI consumers must use this instead of
    /// hashing the encoded payload on the UI thread.
    pub artwork_revision: u64,
    /// Windows playback type: 0 unknown, 1 music, 2 video, 3 image.
    pub playback_kind: u8,
}

impl MediaSessionSnapshot {
    pub fn is_usable(&self) -> bool {
        !matches!(self.status, PlaybackStatus::Closed)
    }

    pub fn is_musicbee(&self) -> bool {
        let app_id = self.app_id.to_ascii_lowercase();
        let source = self.source.to_ascii_lowercase();
        app_id.contains("musicbee") || source.contains("musicbee")
    }

    pub fn position_label(&self) -> String {
        let position = format_media_time(self.position_secs);
        let duration = self
            .duration_secs
            .map(format_media_time)
            .unwrap_or_else(|| "--:--".to_string());
        format!("{position} / {duration}")
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum MediaSelection {
    #[default]
    Auto,
    PreferMusicBee,
    Explicit(String),
}

const MAX_SELECTION_ID_CHARS: usize = 256;

fn valid_selection_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && value.chars().count() <= MAX_SELECTION_ID_CHARS
        && !value.chars().any(char::is_control)
}

impl MediaSelection {
    pub fn parse(value: &str) -> Self {
        let value = value.trim();
        if value.eq_ignore_ascii_case("musicbee") || value.eq_ignore_ascii_case("prefer-musicbee") {
            Self::PreferMusicBee
        } else if let Some(session_id) = value.strip_prefix("explicit:") {
            let session_id = session_id.trim();
            if !valid_selection_id(session_id) {
                Self::Auto
            } else {
                Self::Explicit(session_id.to_string())
            }
        } else {
            Self::Auto
        }
    }

    pub fn storage_key(&self) -> String {
        match self {
            Self::Auto => "auto".to_string(),
            Self::PreferMusicBee => "prefer-musicbee".to_string(),
            Self::Explicit(session_id) => format!("explicit:{session_id}"),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Auto => "Auto selection".to_string(),
            Self::PreferMusicBee => "Prefer MusicBee".to_string(),
            Self::Explicit(session_id) => format!("Explicit · {session_id}"),
        }
    }
}

/// Selects a usable session without retaining native session objects.
///
/// An explicit session that disappears falls back to the system current session,
/// then to the first usable session. This mirrors the dashboard's recovery
/// behavior while keeping selection deterministic for tests and the UI.
pub fn select_session(
    sessions: &[MediaSessionSnapshot],
    selection: &MediaSelection,
    current_session_id: Option<&str>,
) -> Option<usize> {
    let current = || {
        current_session_id
            .and_then(|id| sessions.iter().position(|session| session.session_id == id))
            .filter(|index| sessions[*index].is_usable())
            .or_else(|| {
                sessions
                    .iter()
                    .position(|session| session.is_current && session.is_usable())
            })
    };
    let first_usable = || sessions.iter().position(MediaSessionSnapshot::is_usable);

    match selection {
        MediaSelection::Explicit(session_id) => sessions
            .iter()
            .position(|session| session.session_id == *session_id && session.is_usable())
            .or_else(current)
            .or_else(first_usable),
        MediaSelection::PreferMusicBee => sessions
            .iter()
            .position(|session| session.is_usable() && session.is_musicbee())
            .or_else(current)
            .or_else(first_usable),
        MediaSelection::Auto => current().or_else(first_usable),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaStatus {
    Unavailable,
    NoSession,
    Ready,
    Playing,
    Paused,
    Stopped,
    Stale,
}

impl MediaStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::NoSession => "no session",
            Self::Ready => "ready",
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Stale => "stale",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaSnapshot {
    pub status: MediaStatus,
    pub session: Option<MediaSessionSnapshot>,
}

impl Default for MediaSnapshot {
    fn default() -> Self {
        Self::unavailable()
    }
}

impl MediaSnapshot {
    pub fn unavailable() -> Self {
        Self {
            status: MediaStatus::Unavailable,
            session: None,
        }
    }

    pub fn no_session() -> Self {
        Self {
            status: MediaStatus::NoSession,
            session: None,
        }
    }

    pub fn from_session(session: MediaSessionSnapshot) -> Self {
        let status = match session.status {
            PlaybackStatus::Playing => MediaStatus::Playing,
            PlaybackStatus::Paused => MediaStatus::Paused,
            PlaybackStatus::Stopped => MediaStatus::Stopped,
            PlaybackStatus::Changing | PlaybackStatus::Unknown => MediaStatus::Ready,
            PlaybackStatus::Closed => MediaStatus::NoSession,
        };
        Self {
            status,
            session: Some(session),
        }
    }

    pub fn status_label(&self) -> String {
        match self.status {
            MediaStatus::Unavailable => "Media · unavailable · native provider not enabled".into(),
            MediaStatus::NoSession => "Media · no active session".into(),
            status => format!("Media · {}", status.label()),
        }
    }

    pub fn title_label(&self) -> &str {
        self.session
            .as_ref()
            .map(|session| session.title.trim())
            .filter(|title| !title.is_empty())
            .unwrap_or("No media session selected")
    }

    pub fn artist_label(&self) -> &str {
        self.session
            .as_ref()
            .map(|session| session.artist.trim())
            .filter(|artist| !artist.is_empty())
            .unwrap_or("—")
    }

    pub fn album_label(&self) -> &str {
        self.session
            .as_ref()
            .map(|session| session.album.trim())
            .filter(|album| !album.is_empty())
            .unwrap_or("—")
    }

    pub fn source_label(&self) -> &str {
        self.session
            .as_ref()
            .map(|session| session.source.trim())
            .filter(|source| !source.is_empty())
            .unwrap_or("Provider unavailable")
    }

    pub fn position_label(&self) -> String {
        self.session
            .as_ref()
            .map(MediaSessionSnapshot::position_label)
            .unwrap_or_else(|| "--:-- / --:--".to_string())
    }

    pub fn capabilities(&self) -> MediaCapabilities {
        self.session
            .as_ref()
            .map(|session| session.capabilities)
            .unwrap_or_default()
    }

    pub fn shuffle_label(&self) -> &'static str {
        self.session
            .as_ref()
            .map(|session| {
                if session.shuffle_enabled {
                    "shuffle on"
                } else {
                    "shuffle off"
                }
            })
            .unwrap_or("shuffle")
    }

    pub fn repeat_label(&self) -> &'static str {
        self.session
            .as_ref()
            .map(|session| session.repeat_mode.label())
            .unwrap_or("repeat")
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MediaHistoryItem {
    pub app_id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub youtube_video_id: Option<String>,
    pub last_seen_ms: u64,
}

impl MediaHistoryItem {
    fn matches_session(&self, session: &MediaSessionSnapshot) -> bool {
        normalized(&self.app_id) == normalized(&session.app_id)
            && normalized(&self.title) == normalized(&session.title)
            && normalized(&self.artist) == normalized(&session.artist)
    }

    pub fn label(&self) -> String {
        let artist = self.artist.trim();
        let artist = if artist.is_empty() {
            "Unknown artist"
        } else {
            artist
        };
        let source = self.app_id.split('.').next().unwrap_or("Unknown player");
        let duration = self.duration_secs.map_or_else(
            || "--:--".to_string(),
            |seconds| format_media_time(seconds as f64),
        );
        format!("{}  ·  {duration}\n{artist} · {source}", self.title)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaHistory {
    items: Vec<MediaHistoryItem>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct MediaHistoryEnvelope {
    schema_version: u32,
    items: Vec<MediaHistoryItem>,
}

impl MediaHistory {
    pub fn items(&self) -> &[MediaHistoryItem] {
        &self.items
    }

    pub fn rows(&self) -> Vec<String> {
        if self.items.is_empty() {
            return vec!["No listening history yet".to_string()];
        }
        self.items.iter().map(MediaHistoryItem::label).collect()
    }

    /// Records only a non-empty, currently playing session.
    ///
    /// Re-recording the same `(app_id, title, artist)` moves the item to the
    /// front and updates album/duration metadata without growing the list.
    pub fn record(&mut self, session: &MediaSessionSnapshot, now_ms: u64) -> bool {
        if !session.status.is_playing() || session.title.trim().is_empty() {
            return false;
        }
        let duration_secs = session
            .duration_secs
            .filter(|duration| duration.is_finite() && *duration >= 0.0)
            .map(|duration| duration.round() as u64);
        let mut item = MediaHistoryItem {
            app_id: session.app_id.trim().to_string(),
            title: session.title.trim().to_string(),
            artist: session.artist.trim().to_string(),
            album: session.album.trim().to_string(),
            duration_secs,
            youtube_video_id: youtube_video_id_from_title(&session.title),
            last_seen_ms: now_ms,
        };
        if self.items.first().is_some_and(|old| {
            old.matches_session(session)
                && (item.artist.is_empty() || old.artist == item.artist)
                && (item.album.is_empty() || old.album == item.album)
                && (item.duration_secs.is_none() || old.duration_secs == item.duration_secs)
        }) {
            return false;
        }
        if let Some(index) = self
            .items
            .iter()
            .position(|old| old.matches_session(session))
        {
            let old = self.items.remove(index);
            if item.artist.is_empty() {
                item.artist = old.artist;
            }
            if item.album.is_empty() {
                item.album = old.album;
            }
            if item.duration_secs.is_none() {
                item.duration_secs = old.duration_secs;
            }
        }
        self.items.insert(0, item);
        self.items.truncate(HISTORY_LIMIT);
        true
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// Cache a browser-history match only while the source history row is
    /// still present. The caller passes the original row snapshot so a slow
    /// lookup cannot attach a link to a different row after history changes.
    pub fn cache_resolved_youtube_video_id(
        &mut self,
        target: &MediaHistoryItem,
        video_id: &str,
    ) -> bool {
        if !is_valid_youtube_video_id(video_id) {
            return false;
        }
        let Some(item) = self.items.iter_mut().find(|item| {
            item.app_id == target.app_id
                && item.title == target.title
                && item.artist == target.artist
                && item.album == target.album
                && item.last_seen_ms == target.last_seen_ms
        }) else {
            return false;
        };
        item.youtube_video_id = Some(video_id.to_string());
        true
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        let envelope: MediaHistoryEnvelope = serde_json::from_str(&text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid media history: {error}"),
            )
        })?;
        if envelope.schema_version > HISTORY_SCHEMA_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "media history schema {} is newer than {}",
                    envelope.schema_version, HISTORY_SCHEMA_VERSION
                ),
            ));
        }
        let mut history = Self::default();
        for mut item in envelope.items {
            if item.title.trim().is_empty() || history.items.iter().any(|old| old == &item) {
                continue;
            }
            item.youtube_video_id = item
                .youtube_video_id
                .as_deref()
                .filter(|id| is_valid_youtube_video_id(id))
                .map(str::to_string)
                .or_else(|| youtube_video_id_from_title(&item.title));
            history.items.push(item);
            if history.items.len() == HISTORY_LIMIT {
                break;
            }
        }
        Ok(history)
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        let Some(parent) = path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "media history path has no parent",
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
        let envelope = MediaHistoryEnvelope {
            schema_version: HISTORY_SCHEMA_VERSION,
            items: self.items.clone(),
        };
        let serialized = serde_json::to_vec_pretty(&envelope)?;
        let result = (|| {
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
                    fs::remove_file(path)?;
                    fs::rename(&temporary_path, path)
                }
                Err(error) => Err(error),
            }
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary_path);
        }
        result
    }

    pub fn path() -> PathBuf {
        crate::settings::settings_path().with_file_name("dashboard-media-history.json")
    }
}

fn normalized(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn youtube_video_id_from_title(title: &str) -> Option<String> {
    if let Some(id) = youtube_video_id_from_url(title) {
        return Some(id);
    }

    // yt-dlp-style titles commonly preserve the source ID as a final
    // " [video-id]" suffix. Only that explicit marker is treated as a link.
    let title = title.trim();
    let id = title.strip_suffix(']')?.rsplit_once(" [")?.1;
    is_valid_youtube_video_id(id).then(|| id.to_string())
}

pub fn youtube_video_id_from_url(value: &str) -> Option<String> {
    for raw_token in value.split_whitespace() {
        let token = raw_token.trim_matches(|character: char| {
            matches!(
                character,
                '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | '.' | ';'
            )
        });
        let Some(url) = token.strip_prefix("https://") else {
            continue;
        };
        let Some((host, path_and_query)) = url.split_once('/') else {
            continue;
        };
        let host = host.to_ascii_lowercase();
        if !matches!(
            host.as_str(),
            "youtube.com"
                | "www.youtube.com"
                | "m.youtube.com"
                | "music.youtube.com"
                | "youtu.be"
                | "www.youtu.be"
        ) {
            continue;
        }

        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        let path = path.split('#').next().unwrap_or_default();
        let candidate = if matches!(host.as_str(), "youtu.be" | "www.youtu.be") {
            path.split('/').next().unwrap_or_default()
        } else if path == "watch" {
            let Some(value) = query.split('&').find_map(|parameter| {
                let (key, value) = parameter.split_once('=')?;
                (key == "v").then_some(value)
            }) else {
                continue;
            };
            value
        } else {
            let mut segments = path.split('/');
            let Some(kind) = segments.next() else {
                continue;
            };
            match kind {
                "embed" | "shorts" | "live" => {
                    let Some(candidate) = segments.next() else {
                        continue;
                    };
                    candidate
                }
                _ => continue,
            }
        };
        if is_valid_youtube_video_id(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn is_valid_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn format_media_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".to_string();
    }
    let total = seconds.round() as u64;
    let hours = total / 3_600;
    let minutes = (total / 60) % 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MediaCapabilities, MediaHistory, MediaSelection, MediaSessionSnapshot, PlaybackStatus,
        RepeatMode, format_media_time, select_session,
    };
    use std::{fs, path::PathBuf};

    fn session(
        id: &str,
        app_id: &str,
        title: &str,
        status: PlaybackStatus,
    ) -> MediaSessionSnapshot {
        MediaSessionSnapshot {
            session_id: id.to_string(),
            app_id: app_id.to_string(),
            source: app_id.to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            status,
            position_secs: 62.0,
            duration_secs: Some(245.0),
            playback_rate: 1.0,
            capabilities: MediaCapabilities {
                can_play: true,
                can_pause: true,
                can_toggle_play_pause: false,
                can_previous: true,
                can_next: true,
                can_shuffle: true,
                can_repeat: true,
                can_seek: true,
            },
            shuffle_enabled: false,
            repeat_mode: RepeatMode::None,
            is_current: false,
            artwork_bytes: None,
            artwork_rgba: None,
            artwork_revision: 0,
            playback_kind: 0,
        }
    }

    #[test]
    fn selection_prefers_musicbee_and_recovers_removed_explicit_session() {
        let mut current = session("current", "spotify", "Current", PlaybackStatus::Playing);
        current.is_current = true;
        let sessions = vec![
            session("closed", "musicbee", "Closed", PlaybackStatus::Closed),
            session("bee", "MusicBee", "Bee", PlaybackStatus::Paused),
            current,
        ];
        assert_eq!(
            select_session(&sessions, &MediaSelection::PreferMusicBee, None),
            Some(1)
        );
        assert_eq!(
            select_session(
                &sessions,
                &MediaSelection::Explicit("gone".into()),
                Some("current")
            ),
            Some(2)
        );
        assert_eq!(
            select_session(&sessions, &MediaSelection::Auto, None),
            Some(2)
        );
    }

    #[test]
    fn selection_preferences_have_stable_keys_and_labels() {
        assert_eq!(
            MediaSelection::parse("musicbee"),
            MediaSelection::PreferMusicBee
        );
        assert_eq!(
            MediaSelection::parse("prefer-musicbee").storage_key(),
            "prefer-musicbee"
        );
        let explicit = MediaSelection::parse("explicit:app#2");
        assert_eq!(explicit.storage_key(), "explicit:app#2");
        assert!(explicit.label().contains("app#2"));
        assert_eq!(MediaSelection::parse("explicit:"), MediaSelection::Auto);
        assert_eq!(
            MediaSelection::parse("explicit:bad\nvalue"),
            MediaSelection::Auto
        );
        assert_eq!(
            MediaSelection::parse(&format!("explicit:{}", "x".repeat(257))),
            MediaSelection::Auto
        );
    }

    #[test]
    fn history_is_playing_only_deduplicated_and_bounded() {
        let mut history = MediaHistory::default();
        let mut playing = session("one", "spotify", "Song", PlaybackStatus::Playing);
        playing.status = PlaybackStatus::Paused;
        assert!(!history.record(&playing, 1));
        playing.status = PlaybackStatus::Playing;
        playing.title.clear();
        assert!(!history.record(&playing, 2));
        playing.title = "Song".to_string();
        assert!(history.record(&playing, 3));
        assert!(!history.record(&playing, 4));
        assert_eq!(history.items()[0].last_seen_ms, 3);
        playing.album = "Updated".to_string();
        assert!(history.record(&playing, 4));
        assert_eq!(history.items().len(), 1);
        assert_eq!(history.items()[0].album, "Updated");
        for index in 0..(super::HISTORY_LIMIT + 2) {
            let mut next = session(
                &format!("{index}"),
                "spotify",
                &format!("Song {index}"),
                PlaybackStatus::Playing,
            );
            history.record(&next, index as u64);
            next.title.clear();
        }
        assert_eq!(history.items().len(), super::HISTORY_LIMIT);
        assert_eq!(history.rows().len(), super::HISTORY_LIMIT);
    }

    #[test]
    fn history_round_trip_is_atomic() {
        let root = std::env::temp_dir().join(format!("darkboard-media-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path = root.join("history.json");
        let mut history = MediaHistory::default();
        history.record(
            &session("one", "spotify", "Song", PlaybackStatus::Playing),
            42,
        );
        history.save_atomic(&path).unwrap();
        let loaded = MediaHistory::load(&path).unwrap();
        assert_eq!(loaded, history);
        let entries: Vec<PathBuf> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, vec![path]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn time_labels_are_compact_and_safe() {
        assert_eq!(format_media_time(62.4), "01:02");
        assert_eq!(format_media_time(3_662.0), "1:01:02");
        assert_eq!(format_media_time(f64::NAN), "--:--");
    }
}
