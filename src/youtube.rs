//! Safe, process-free support for YouTube audio downloads through `yt-dlp`.
//!
//! The UI or application shell owns process spawning. This module owns the
//! persisted choices and produces a validated, shell-free argument list.

use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
};

/// Prefix emitted by yt-dlp for each downloadable percentage update.
pub const PROGRESS_MARKER: &str = "__DARKBOARD_PROGRESS__";
/// Prefix emitted by yt-dlp after the downloaded media file has been moved.
pub const OUTPUT_PATH_MARKER: &str = "__DARKBOARD_FILE__";

/// Selects the media output produced by `yt-dlp`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YoutubeFormat {
    Mp3,
    BestVideo,
}

impl YoutubeFormat {
    /// Parses the stable UI/API values for supported output formats.
    pub fn parse(value: &str) -> Result<Self, YoutubeError> {
        match value {
            "mp3" => Ok(Self::Mp3),
            "video" => Ok(Self::BestVideo),
            _ => Err(YoutubeError::InvalidFormat),
        }
    }
}

/// Preferences persisted separately from the main application settings.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct YoutubePreferences {
    /// The YouTube page to download audio from. An empty value means no URL is selected.
    pub url: String,
    /// Destination directory passed to `yt-dlp` with `--paths`.
    pub download_directory: PathBuf,
}

impl Default for YoutubePreferences {
    fn default() -> Self {
        Self {
            url: String::new(),
            download_directory: default_download_directory(),
        }
    }
}

impl YoutubePreferences {
    /// Normalizes untrusted persisted input without panicking.
    pub fn sanitize(&mut self) {
        self.url = sanitize_url(&self.url);
        if !is_safe_directory(&self.download_directory) {
            self.download_directory = default_download_directory();
        }
    }

    /// Returns an error suitable for displaying before starting a download.
    pub fn validate(&self) -> Result<(), YoutubeError> {
        if !is_youtube_url(&self.url) {
            return Err(YoutubeError::InvalidUrl);
        }
        if !is_safe_directory(&self.download_directory) {
            return Err(YoutubeError::InvalidDownloadDirectory);
        }
        Ok(())
    }
}

/// Returns the dedicated preferences file beside `settings.json`.
///
/// For example, `C:/Darkboard/settings.json` becomes
/// `C:/Darkboard/youtube.json`.
pub fn preferences_path(settings_path: &Path) -> PathBuf {
    settings_path.with_file_name("youtube.json")
}

/// Builds the `yt-dlp` arguments for the selected output format.
///
/// The returned values are process arguments, not a shell command. In
/// particular, paths and URLs are never interpolated into a command string.
pub fn ytdlp_arguments(
    preferences: &YoutubePreferences,
    node_runtime: &Path,
    format: YoutubeFormat,
) -> Result<Vec<OsString>, YoutubeError> {
    preferences.validate()?;
    if !is_safe_runtime_path(node_runtime) {
        return Err(YoutubeError::InvalidNodeRuntime);
    }

    let node_runtime = node_runtime
        .to_str()
        .ok_or(YoutubeError::InvalidNodeRuntime)?;

    let mut arguments = vec![
        // Never inherit a user's yt-dlp configuration: it could change the
        // output path or post-processing behavior this UI promises.
        "--ignore-config".into(),
        // Keep print-template paths in UTF-8 even when Windows' console code
        // page cannot represent a filename.
        "--encoding".into(),
        "utf-8".into(),
        "--no-colors".into(),
        "--no-playlist".into(),
        "--format".into(),
    ];
    match format {
        YoutubeFormat::Mp3 => arguments.extend([
            "bestaudio".into(),
            "--extract-audio".into(),
            "--audio-format".into(),
            "mp3".into(),
        ]),
        YoutubeFormat::BestVideo => arguments.extend([
            "bestvideo*+bestaudio/best".into(),
            "--merge-output-format".into(),
            "mkv".into(),
        ]),
    }
    arguments.extend([
        "--paths".into(),
        preferences.download_directory.clone().into_os_string(),
        "--js-runtimes".into(),
        format!("node:{node_runtime}").into(),
        // --print suppresses progress unless --progress is explicit.
        "--progress".into(),
        "--newline".into(),
        "--progress-template".into(),
        format!("download:{PROGRESS_MARKER}%(progress._percent_str)s").into(),
        "--print".into(),
        format!("after_move:{OUTPUT_PATH_MARKER}%(filepath)s").into(),
        "--".into(),
        preferences.url.clone().into(),
    ]);
    Ok(arguments)
}

/// Parses a percentage record emitted by [`ytdlp_arguments`].
pub fn parse_progress_marker(line: &str) -> Option<f32> {
    let value = line.strip_prefix(PROGRESS_MARKER)?.trim().strip_suffix('%')?.trim();
    let percent = value.parse::<f32>().ok()?;
    (percent.is_finite() && (0.0..=100.0).contains(&percent)).then_some(percent / 100.0)
}

/// Returns the raw filepath emitted by the `after_move` print template.
pub fn parse_output_path_marker(line: &str) -> Option<PathBuf> {
    let path = strip_line_ending(line.strip_prefix(OUTPUT_PATH_MARKER)?);
    (!path.is_empty() && !path.contains('\0')).then(|| PathBuf::from(path))
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum YoutubeError {
    InvalidUrl,
    InvalidDownloadDirectory,
    InvalidNodeRuntime,
    InvalidFormat,
}

impl fmt::Display for YoutubeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidUrl => "enter a valid YouTube URL",
            Self::InvalidDownloadDirectory => "choose an absolute download directory",
            Self::InvalidNodeRuntime => "choose an absolute Node runtime path",
            Self::InvalidFormat => "choose a supported YouTube output format",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for YoutubeError {}

fn default_download_directory() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("Downloads"))
        .unwrap_or_else(|| std::env::temp_dir().join("Darkboard Downloads"))
}

fn sanitize_url(value: &str) -> String {
    let trimmed = value.trim();
    is_youtube_url(trimmed).then(|| trimmed.to_owned()).unwrap_or_default()
}

fn is_youtube_url(value: &str) -> bool {
    if value.is_empty() || value.chars().any(|character| character.is_control() || character.is_whitespace()) {
        return false;
    }

    let Some(remainder) = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    else {
        return false;
    };
    if remainder.contains('@') {
        return false;
    }
    let host = remainder
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();

    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host.ends_with(".youtu.be")
}

fn is_safe_directory(path: &Path) -> bool {
    path.is_absolute() && !path.as_os_str().is_empty() && !path.to_string_lossy().contains('\0')
}

fn is_safe_runtime_path(path: &Path) -> bool {
    is_safe_directory(path) && path.to_str().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn absolute_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    #[test]
    fn defaults_are_safe_and_incomplete() {
        let preferences = YoutubePreferences::default();
        assert!(preferences.url.is_empty());
        assert!(preferences.download_directory.is_absolute());
        assert_eq!(preferences.validate(), Err(YoutubeError::InvalidUrl));
    }

    #[test]
    fn sanitization_discards_malformed_persisted_values() {
        let mut preferences: YoutubePreferences = serde_json::from_str(
            r#"{"url":" javascript:alert(1) ","download_directory":"relative"}"#,
        )
        .unwrap();
        preferences.sanitize();

        assert!(preferences.url.is_empty());
        assert!(preferences.download_directory.is_absolute());
    }

    #[test]
    fn preferences_file_is_a_sibling_of_settings() {
        assert_eq!(
            preferences_path(Path::new("C:/Darkboard/settings.json")),
            PathBuf::from("C:/Darkboard/youtube.json"),
        );
    }

    #[test]
    fn builds_audio_only_mp3_arguments() {
        let preferences = YoutubePreferences {
            url: "https://www.youtube.com/watch?v=abc123".into(),
            download_directory: absolute_path("youtube-downloads"),
        };
        let node = absolute_path("node.exe");
        let arguments = ytdlp_arguments(&preferences, &node, YoutubeFormat::Mp3).unwrap();
        let arguments: Vec<String> = arguments
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect();

        assert_eq!(
            arguments,
            vec![
                "--ignore-config",
                "--encoding",
                "utf-8",
                "--no-colors",
                "--no-playlist",
                "--format",
                "bestaudio",
                "--extract-audio",
                "--audio-format",
                "mp3",
                "--paths",
                preferences.download_directory.to_str().unwrap(),
                "--js-runtimes",
                &format!("node:{}", node.display()),
                "--progress",
                "--newline",
                "--progress-template",
                &format!("download:{PROGRESS_MARKER}%(progress._percent_str)s"),
                "--print",
                &format!("after_move:{OUTPUT_PATH_MARKER}%(filepath)s"),
                "--",
                "https://www.youtube.com/watch?v=abc123",
            ]
        );
    }

    #[test]
    fn builds_best_quality_video_arguments_without_audio_extraction() {
        let preferences = YoutubePreferences {
            url: "https://youtu.be/abc123".into(),
            download_directory: absolute_path("youtube-downloads"),
        };
        let node = absolute_path("node.exe");
        let arguments = ytdlp_arguments(&preferences, &node, YoutubeFormat::BestVideo).unwrap();
        let arguments: Vec<String> = arguments.into_iter().map(|arg| arg.into_string().unwrap()).collect();
        let position = arguments.iter().position(|arg| arg == "--format").unwrap();
        assert_eq!(&arguments[position..position + 4], ["--format", "bestvideo*+bestaudio/best", "--merge-output-format", "mkv"]);
        assert!(!arguments.iter().any(|arg| arg == "--extract-audio" || arg == "--audio-format"));
        assert!(arguments.contains(&"--encoding".into()));
        assert!(arguments.contains(&"--no-colors".into()));
        assert!(arguments.contains(&format!("download:{PROGRESS_MARKER}%(progress._percent_str)s")));
        assert!(arguments.contains(&format!("after_move:{OUTPUT_PATH_MARKER}%(filepath)s")));
        assert!(arguments.contains(&format!("node:{}", node.display())));
    }

    #[test]
    fn parses_only_supported_formats() {
        assert_eq!(YoutubeFormat::parse("mp3"), Ok(YoutubeFormat::Mp3));
        assert_eq!(YoutubeFormat::parse("video"), Ok(YoutubeFormat::BestVideo));
        assert_eq!(YoutubeFormat::parse("wav"), Err(YoutubeError::InvalidFormat));
    }

    #[test]
    fn rejects_non_youtube_urls_and_relative_runtime_paths() {
        let preferences = YoutubePreferences {
            url: "https://example.com/video".into(),
            download_directory: absolute_path("youtube-downloads"),
        };
        assert_eq!(
            ytdlp_arguments(&preferences, &absolute_path("node.exe"), YoutubeFormat::Mp3),
            Err(YoutubeError::InvalidUrl)
        );

        let preferences = YoutubePreferences {
            url: "https://youtu.be/abc123".into(),
            ..preferences
        };
        assert_eq!(
            ytdlp_arguments(&preferences, Path::new("node.exe"), YoutubeFormat::Mp3),
            Err(YoutubeError::InvalidNodeRuntime)
        );
    }

    #[test]
    fn parses_only_bounded_progress_markers() {
        assert_eq!(parse_progress_marker("__DARKBOARD_PROGRESS__ 42.5%"), Some(0.425));
        assert_eq!(parse_progress_marker("__DARKBOARD_PROGRESS__ 101%"), None);
        assert_eq!(parse_progress_marker("[download] 42.5%"), None);
    }

    #[test]
    fn parses_output_path_markers_without_trimming_filename_whitespace() {
        assert_eq!(
            parse_output_path_marker("__DARKBOARD_FILE__C:/Downloads/song.mp3"),
            Some(PathBuf::from("C:/Downloads/song.mp3"))
        );
        assert_eq!(
            parse_output_path_marker("__DARKBOARD_FILE__ fullwidth ＡＢＣ .mp3\r\n"),
            Some(PathBuf::from(" fullwidth ＡＢＣ .mp3"))
        );
        assert_eq!(parse_output_path_marker("__DARKBOARD_FILE__"), None);
    }
}
