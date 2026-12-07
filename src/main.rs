#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{
    cell::RefCell,
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread,
    time::{Duration, Instant},
};
use slint::{CloseRequestResponse, Model, PhysicalPosition, PhysicalSize, Timer, TimerMode};
slint::include_modules!();

#[cfg(any(all(windows, feature = "ai-local"), feature = "codex-live", feature = "copilot-live"))]
mod ai_copy;
#[cfg(all(windows, feature = "ai-local"))]
mod ai_ui;
#[cfg(all(windows, feature = "ai-voice"))]
mod ai_voice_preferences;
#[cfg(all(windows, feature = "ai-voice"))]
mod ai_voice_ui;
mod theme_icons;

use darkboard_poc::{
    activity, app_log, attention, calculator, clipboard, home, lab, media, notes, settings,
    settings_file_picker, state, notification_sound::{SoundPreferences, SoundEvent},
    reminders, todo, utilities, water, weather, youtube,
};
use darkboard_poc::{info, warn};

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(all(feature = "window-platform", windows))]
use darkboard_poc::native_window;

/// Enabled feature names, for the startup log line.
fn active_features() -> String {
    let mut features: Vec<&str> = Vec::new();
    macro_rules! push {
        ($($name:literal),* $(,)?) => { $( if cfg!(feature = $name) { features.push($name); } )* };
    }
    push!(
        "renderer-software",
        "renderer-femtovg",
        "home-platform",
        "weather-live",
        "media-live",
        "lab-live",
        "window-platform",
        "shell-platform",
        "tray-live",
        "shell-spike",
        "shell-live",
        "hook-live",
        "telemetry-platform",
        "gpu-adapters-live",
        "telemetry-live",
        "process-live",
        "io-live",
        "drive-live",
        "codex-live",
        "copilot-live",
        "ai-local",
    );
    features.join(" ")
}

#[cfg(any(feature = "codex-live", feature = "copilot-live", all(windows, feature = "ai-local")))]
fn ai_message_row(user: bool, body: String) -> AiMessageRow {
    let styled = if user || body.is_empty() {
        slint::StyledText::from_plain_text(&body)
    } else {
        slint::StyledText::from_markdown(&body)
            .unwrap_or_else(|_| slint::StyledText::from_plain_text(&body))
    };
    AiMessageRow { user, body: body.into(), styled }
}

#[cfg(any(feature = "codex-live", feature = "copilot-live", all(windows, feature = "ai-local")))]
fn ai_history_matches(query: &str, title: &str, model: &str) -> bool {
    query.is_empty() || title.to_lowercase().contains(query) || model.to_lowercase().contains(query)
}

#[cfg(feature = "codex-live")]
#[derive(Default)]
struct CodexHistoryView {
    entries: Vec<darkboard_poc::codex_live::HistoryEntry>,
    selected: Option<String>,
}

#[cfg(feature = "codex-live")]
impl CodexHistoryView {
    fn publish(&self, ui: &AppWindow) {
        let query = ui.get_ai_history_query().trim().to_lowercase();
        let selected = self.entries.iter().find(|entry| self.selected.as_deref() == Some(&entry.id));
        ui.set_codex_chat_title(selected.map(|entry| entry.title.as_str()).unwrap_or_default().into());
        ui.set_codex_has_selection(selected.is_some());
        ui.set_codex_history(slint::ModelRc::new(slint::VecModel::from_iter(
            self.entries.iter().filter(|entry| ai_history_matches(&query, &entry.title, &entry.model)).map(|entry| AiHistoryRow {
                key: entry.id.as_str().into(),
                slot: -1,
                title: entry.title.as_str().into(),
                model: entry.model.as_str().into(),
                selected: self.selected.as_deref() == Some(&entry.id),
            }),
        )));
    }
}

#[cfg(feature = "copilot-live")]
#[derive(Default)]
struct CopilotHistoryView {
    entries: Vec<darkboard_poc::copilot_live::HistoryEntry>,
    selected: Option<String>,
}

#[cfg(feature = "copilot-live")]
impl CopilotHistoryView {
    fn publish(&self, ui: &AppWindow) {
        let query = ui.get_ai_history_query().trim().to_lowercase();
        let selected = self.entries.iter().find(|entry| self.selected.as_deref() == Some(&entry.id));
        ui.set_copilot_chat_title(selected.map(|entry| entry.title.as_str()).unwrap_or_default().into());
        ui.set_copilot_has_selection(selected.is_some());
        ui.set_copilot_history(slint::ModelRc::new(slint::VecModel::from_iter(
            self.entries.iter().filter(|entry| ai_history_matches(&query, &entry.title, &entry.model)).map(|entry| AiHistoryRow {
                key: entry.id.as_str().into(),
                slot: -1,
                title: entry.title.as_str().into(),
                model: entry.model.as_str().into(),
                selected: self.selected.as_deref() == Some(&entry.id),
            }),
        )));
    }
}

mod wiring;

fn weather_string_model(rows: Vec<String>) -> slint::ModelRc<slint::SharedString> {
    slint::ModelRc::new(slint::VecModel::from_iter(
        rows.into_iter().map(slint::SharedString::from),
    ))
}

#[cfg(any(feature = "codex-live", feature = "copilot-live"))]
use darkboard_poc::workspace_picker;

#[cfg(all(feature = "renderer-software", feature = "renderer-femtovg"))]
compile_error!("select exactly one POC renderer feature");

#[cfg(feature = "renderer-femtovg")]
const RENDERER_NAME: &str = "femtovg";

#[cfg(all(not(feature = "renderer-femtovg"), feature = "renderer-software"))]
const RENDERER_NAME: &str = "software";

#[cfg(not(any(feature = "renderer-femtovg", feature = "renderer-software")))]
const RENDERER_NAME: &str = "unspecified";

#[derive(Clone)]
struct FocusTimerState {
    total_seconds: u32,
    remaining_seconds: u32,
    mode: &'static str,
    running: bool,
    sound_enabled: bool,
}

impl Default for FocusTimerState {
    fn default() -> Self {
        Self {
            total_seconds: 25 * 60,
            remaining_seconds: 25 * 60,
            mode: "Focus",
            running: false,
            sound_enabled: true,
        }
    }
}

fn apply_focus_timer(ui: &AppWindow, state: &FocusTimerState) {
    let minutes = state.remaining_seconds / 60;
    let seconds = state.remaining_seconds % 60;
    ui.set_timer_display_text(format!("{minutes:02}:{seconds:02}").into());
    ui.set_timer_minutes_text(format!("{minutes:02}").into());
    ui.set_timer_seconds_text(format!("{seconds:02}").into());
    ui.set_timer_mode_text(state.mode.into());
    ui.set_timer_progress(if state.total_seconds == 0 {
        1.0
    } else {
        1.0 - state.remaining_seconds as f32 / state.total_seconds as f32
    });
    ui.set_timer_running(state.running);
    ui.set_timer_sound_enabled(state.sound_enabled);
    let status = if state.running {
        format!("{} session · in progress", state.mode)
    } else if state.remaining_seconds == 0 {
        format!("{} session · complete", state.mode)
    } else {
        format!("{} session · ready", state.mode)
    };
    ui.set_timer_status_text(status.into());
}

fn parse_custom_timer_duration(minutes: &str, seconds: &str) -> Result<u32, &'static str> {
    let minutes = minutes.trim().parse::<u32>().map_err(|_| "Minutes must be a number from 0 to 99")?;
    let seconds = seconds.trim().parse::<u32>().map_err(|_| "Seconds must be a number from 0 to 59")?;
    if minutes > 99 {
        return Err("Minutes must be from 0 to 99");
    }
    if seconds > 59 {
        return Err("Seconds must be from 0 to 59");
    }
    let duration = minutes * 60 + seconds;
    if duration == 0 {
        return Err("Choose a duration above 00:00");
    }
    Ok(duration)
}
fn powershell_quote(value: &str) -> String {
    value.replace(char::from(39), "''")
}

fn powershell_command(executable: &str, script: &str) -> Command {
    let mut process = Command::new(executable);
    process.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x08000000);
    }
    process
}

const YOUTUBE_STATUS_LIMIT: usize = 180;
const YOUTUBE_PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(120);

struct YoutubeDownloadControl {
    child: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct YoutubeStreamOutput {
    last_line: Option<String>,
    output_path: Option<PathBuf>,
    error: Option<String>,
}

fn bounded_youtube_line(line: &str) -> Option<String> {
    let line = line.trim();
    (!line.is_empty()).then(|| line.chars().take(YOUTUBE_STATUS_LIMIT).collect())
}

fn read_youtube_stream<R: Read>(stream: R, progress_tx: mpsc::Sender<f32>) -> YoutubeStreamOutput {
    let mut reader = BufReader::new(stream);
    let mut result = YoutubeStreamOutput::default();
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {
                // yt-dlp diagnostics may use the active Windows console code
                // page. Decode those lossily, while preserving valid UTF-8
                // marker paths byte-for-byte as Unicode text.
                let line = String::from_utf8_lossy(&bytes);
                let line = line.strip_suffix('\n').unwrap_or(&line);
                let line = line.strip_suffix('\r').unwrap_or(line);
                if let Some(progress) = youtube::parse_progress_marker(line) {
                    let _ = progress_tx.send(progress);
                    continue;
                }
                if let Some(path) = youtube::parse_output_path_marker(line) {
                    result.output_path = Some(path);
                    continue;
                }
                if let Some(line) = bounded_youtube_line(line) {
                    result.last_line = Some(line);
                }
            }
            Err(error) => {
                result.error = Some(format!("Could not read yt-dlp output: {error}"));
                break;
            }
        }
    }
    result
}

fn youtube_download_kind(format: youtube::YoutubeFormat) -> &'static str {
    match format {
        youtube::YoutubeFormat::Mp3 => "audio",
        youtube::YoutubeFormat::BestVideo => "video",
    }
}

fn verify_youtube_output_path(
    path: &Path,
    download_directory: &Path,
    format: youtube::YoutubeFormat,
) -> Result<PathBuf, String> {
    let directory = download_directory.canonicalize().map_err(|error| {
        format!("download directory could not be resolved: {error}")
    })?;
    let reported_path = resolve_youtube_reported_path(path, &directory);
    let path = reported_path.canonicalize().map_err(|error| {
        format!("yt-dlp reported an output file that could not be resolved: {error}")
    })?;
    let metadata = std::fs::metadata(&path)
        .map_err(|error| format!("could not inspect yt-dlp output: {error}"))?;
    if !metadata.is_file() {
        return Err("yt-dlp reported an output that is not a regular file".into());
    }
    if format == youtube::YoutubeFormat::Mp3
        && !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mp3"))
    {
        return Err("yt-dlp did not produce an MP3 file".into());
    }
    if !path.starts_with(&directory) {
        return Err("yt-dlp reported an output outside the selected download directory".into());
    }
    Ok(path)
}

fn resolve_youtube_reported_path(path: &Path, download_directory: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        download_directory.join(path)
    }
}

fn stop_and_reap_youtube_child(child: &Arc<Mutex<Option<Child>>>) {
    if let Ok(mut child) = child.lock()
        && let Some(child) = child.as_mut()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn youtube_failure_feedback(status: Option<std::process::ExitStatus>, output: &YoutubeStreamOutput) -> String {
    let code = status
        .and_then(|status| status.code())
        .map_or_else(|| "unknown".to_string(), |code| code.to_string());
    output.last_line.as_ref().map_or_else(
        || format!("yt-dlp failed (exit {code})."),
        |detail| format!("yt-dlp failed (exit {code}) · {detail}"),
    )
}

fn ytdlp_command(arguments: &[std::ffi::OsString]) -> Command {
    let mut command = Command::new("yt-dlp");
    command.args(arguments);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

fn execute_embedded_terminal_command(
    command: &str,
    working_directory: &std::path::Path,
) -> (String, String) {
    const CWD_MARKER: &str = "__DARKBOARD_CWD__=";
    let script = format!(
        "$ErrorActionPreference = 'Continue'; [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding; Set-Location -LiteralPath '{}'; try {{ Invoke-Expression '{}' }} catch {{ Write-Error $_ }}; Write-Output ''; [Console]::WriteLine('{}' + (Get-Location).Path)",
        powershell_quote(&working_directory.to_string_lossy()),
        powershell_quote(command),
        CWD_MARKER,
    );
    let output = powershell_command("powershell.exe", &script)
        .output()
        .or_else(|_| powershell_command("pwsh.exe", &script).output());
    match output {
        Ok(output) => {
            let newline = char::from(10);
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let next_directory = if let Some(marker) = combined.rfind(CWD_MARKER) {
                let path_start = marker + CWD_MARKER.len();
                let path = combined[path_start..].lines().next().unwrap_or_default().trim();
                let next = PathBuf::from(path);
                combined.truncate(marker);
                next
            } else {
                working_directory.to_path_buf()
            };
            if !stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with(newline) {
                    combined.push(newline);
                }
                combined.push_str(&stderr);
            }
            if !output.status.success() {
                let code = output.status.code().map_or_else(
                    || "unknown".to_string(),
                    |code| code.to_string(),
                );
                if combined.trim().is_empty() {
                    combined = format!("PowerShell exited with status {code}");
                } else {
                    combined.push_str(&format!("{newline}[exit {code}]"));
                }
            }
            (
                combined.trim_end().to_string(),
                next_directory.to_string_lossy().into_owned(),
            )
        }
        Err(error) => (
            format!("Could not start PowerShell: {error}"),
            working_directory.to_string_lossy().into_owned(),
        ),
    }
}
fn minimize_dashboard(ui: &AppWindow) {
    // Hiding the window removes its taskbar button while the tray icon keeps the app alive.
    if ui.hide().is_ok() {
        ui.set_dashboard_visible(false);
        #[cfg(all(windows, feature = "ai-voice"))]
        ui.global::<VoiceDictation>().invoke_invalidate();
    }
}

fn apply_native_icons(ui: &AppWindow, #[cfg(feature = "shell-live")] tray: Option<&DarkboardTray>) {
    let theme = ui.global::<ThemePalette>();
    let palette = theme_icons::IconPalette {
        light: theme.get_light(),
        accent: theme.get_accent(),
        bright: theme.get_accent_bright(),
        detail: theme.get_good_text(),
    };
    if let Ok(icon) = palette.window() {
        ui.set_native_window_icon(icon);
    }
    #[cfg(feature = "shell-live")]
    if let Some(tray) = tray {
        if let Ok(icon) = palette.tray(false) {
            tray.set_native_tray_icon(icon);
        }
        if let Ok(icon) = palette.tray(true) {
            tray.set_highlighted_tray_icon(icon);
        }
    }
}

#[cfg(feature = "shell-live")]
fn show_dashboard(ui: &AppWindow) -> Result<(), slint::PlatformError> {
    ui.show()?;
    #[cfg(all(feature = "window-platform", windows))]
    if let Some(handle) = native_window::native_handle(ui.window()) {
        native_window::prepare_dashboard_window(handle);
    }
    ui.set_dashboard_visible(true);
    Ok(())
}

#[cfg(all(feature = "window-platform", windows))]
fn watch_dashboard_window(ui: &AppWindow, mut on_tick: impl FnMut(&AppWindow) + 'static) -> Timer {
    // Winit may create the first HWND only after entering the event loop.
    let weak = ui.as_weak();
    Timer::single_shot(Duration::from_millis(100), move || {
        if let Some(ui) = weak.upgrade()
            && let Some(handle) = native_window::native_handle(ui.window())
        {
            native_window::prepare_dashboard_window(handle);
        }
    });

    let timer = Timer::default();
    let weak = ui.as_weak();
    let mut window = native_window::DashboardWindow::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let was_visible = ui.get_dashboard_visible();
        let visible = window.synchronize(ui.window(), was_visible);
        if visible != was_visible {
            ui.set_dashboard_visible(visible);
        }
        if visible {
            on_tick(&ui);
        }
    });
    timer
}

#[cfg(all(windows, any(feature = "window-platform", feature = "home-platform", feature = "ai-local")))]
fn play_focus_timer_completion_sound() {
    use windows_sys::Win32::{System::Diagnostics::Debug::MessageBeep, UI::WindowsAndMessaging::MB_ICONASTERISK};
    unsafe { MessageBeep(MB_ICONASTERISK); }
}

#[cfg(not(all(windows, any(feature = "window-platform", feature = "home-platform", feature = "ai-local"))))]
fn play_focus_timer_completion_sound() {}

fn metric_progress(value: f32) -> f32 {
    if value.is_finite() {
        (value.clamp(0.0, 100.0)) / 100.0
    } else {
        0.0
    }
}

#[derive(Default)]
struct MediaArtworkCache {
    key: u64,
    image: slint::Image,
}

fn media_artwork_key(session: Option<&media::MediaSessionSnapshot>) -> u64 {
    let Some(session) = session else {
        return 0;
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    session.session_id.hash(&mut hasher);
    session.title.hash(&mut hasher);
    session.artist.hash(&mut hasher);
    session.album.hash(&mut hasher);
    session.artwork_revision.hash(&mut hasher);
    hasher.finish()
}

fn apply_metric_labels(ui: &AppWindow, labels: [String; 4], metrics: state::DemoMetrics) {
    let [cpu, memory, gpu, disk] = labels;
    let value = |label: &str| label.split_whitespace().last().unwrap_or("—").to_owned();
    ui.set_cpu_value(value(&cpu).into());
    ui.set_memory_value(value(&memory).into());
    ui.set_gpu_value(value(&gpu).into());
    ui.set_disk_value(value(&disk).into());
    ui.set_cpu_text(cpu.into());
    ui.set_memory_text(memory.into());
    ui.set_gpu_text(gpu.into());
    ui.set_disk_text(disk.into());
    ui.set_cpu_progress(metric_progress(metrics.cpu_percent));
    ui.set_memory_progress(metric_progress(metrics.memory_percent));
    ui.set_gpu_progress(metric_progress(metrics.gpu_percent));
    ui.set_disk_progress(metric_progress(metrics.disk_percent));
}

#[cfg(all(feature = "telemetry-live", windows))]
fn format_capacity_detail(used_bytes: Option<u64>, total_bytes: Option<u64>, name: &str) -> String {
    match (used_bytes, total_bytes) {
        (Some(used), Some(total)) if total > 0 => format!(
            "{:.1} / {:.1} GiB used",
            used as f64 / 1_073_741_824.0,
            total as f64 / 1_073_741_824.0,
        ),
        _ => format!("{name} capacity unavailable"),
    }
}

#[cfg(all(feature = "telemetry-live", windows))]
fn telemetry_cpu_heading(
    snapshot: &darkboard_poc::system_telemetry::SystemTelemetrySnapshot,
) -> String {
    let name = snapshot.cpu_name.trim();
    if name.is_empty() {
        "Processor".to_string()
    } else {
        darkboard_poc::system_telemetry::display_processor_name(name).to_string()
    }
}

#[cfg(all(feature = "telemetry-live", windows))]
fn telemetry_gpu_heading(
    snapshot: &darkboard_poc::system_telemetry::SystemTelemetrySnapshot,
) -> String {
    #[cfg(feature = "gpu-adapters-live")]
    {
        let name = snapshot
            .nvidia_gpu_memory
            .as_ref()
            .map(|memory| memory.name.as_str())
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                snapshot
                    .gpu_adapters
                    .adapters
                    .iter()
                    .find(|adapter| !adapter.is_software && !adapter.is_remote)
                    .map(|adapter| adapter.name.as_ref())
            });
        name.map_or_else(|| "Graphics".to_string(), |name| {
            darkboard_poc::system_telemetry::display_gpu_name(name)
        })
    }
    #[cfg(not(feature = "gpu-adapters-live"))]
    {
        let _ = snapshot;
        "Graphics".to_string()
    }
}

#[cfg(all(feature = "telemetry-live", windows))]
fn telemetry_metric_details(
    snapshot: &darkboard_poc::system_telemetry::SystemTelemetrySnapshot,
) -> [String; 4] {
    let cpu_threads = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .ok();
    let cpu_frequency_label = darkboard_poc::system_telemetry::cpu_frequency_label(
        snapshot.cpu_frequency_mhz,
    );
    let mut cpu_parts = Vec::new();
    if let Some(frequency) = cpu_frequency_label {
        cpu_parts.push(frequency);
    }
    match cpu_threads {
        Some(threads) => cpu_parts.push(format!("{threads} threads")),
        None if cpu_parts.is_empty() => cpu_parts.push("Thread count unavailable".to_string()),
        None => {}
    }
    let cpu_detail = cpu_parts.join(" · ");
    let memory_detail = format_capacity_detail(
        snapshot.memory.used_bytes,
        snapshot.memory.total_bytes,
        "Memory",
    );
    let disk_detail = format_capacity_detail(
        snapshot.disk.used_bytes,
        snapshot.disk.total_bytes,
        "Storage",
    );
    #[cfg(feature = "gpu-adapters-live")]
    let gpu_detail = {
        const GIB: f64 = 1_073_741_824.0;
        snapshot.nvidia_gpu_memory.as_ref().map_or_else(
            || {
                snapshot
                    .gpu_adapters
                    .adapters
                    .iter()
                    .find(|adapter| !adapter.is_software && !adapter.is_remote)
                    .filter(|adapter| adapter.dedicated_video_memory_bytes > 0)
                    .map_or_else(
                        || "VRAM unavailable".to_string(),
                        |adapter| {
                            format!(
                                "{:.1} GiB dedicated VRAM · usage unavailable",
                                adapter.dedicated_video_memory_bytes as f64 / GIB
                            )
                        },
                    )
            },
            |memory| {
                format!(
                    "{:.1} / {:.1} GiB used · {:.1} GiB free",
                    memory.used_bytes as f64 / GIB,
                    memory.total_bytes as f64 / GIB,
                    memory.free_bytes as f64 / GIB,
                )
            },
        )
    };
    #[cfg(not(feature = "gpu-adapters-live"))]
    let gpu_detail = "VRAM unavailable".to_string();

    [cpu_detail, memory_detail, gpu_detail, disk_detail]
}

#[cfg(all(feature = "telemetry-live", windows))]
fn apply_metric_details(ui: &AppWindow, details: [String; 4]) {
    let [cpu, memory, gpu, disk] = details;
    ui.set_cpu_detail_text(cpu.into());
    ui.set_memory_detail_text(memory.into());
    ui.set_gpu_detail_text(gpu.into());
    ui.set_disk_detail_text(disk.into());
}

#[cfg(all(feature = "telemetry-live", windows))]
fn temperature_badge(value_c: Option<f32>, alert_threshold_c: f32) -> (String, bool) {
    value_c
        .filter(|value| value.is_finite() && (-10.0..150.0).contains(value))
        .map_or_else(
            || ("—°C".to_string(), false),
            |value| (format!("{value:.1}°C"), value > alert_threshold_c),
        )
}

#[cfg(all(feature = "telemetry-live", windows))]
fn apply_temperature_badges(
    ui: &AppWindow,
    cpu_c: Option<f32>,
    gpu_c: Option<f32>,
    cpu_limit_c: f32,
    gpu_limit_c: f32,
) {
    let (cpu_text, cpu_alert) = temperature_badge(cpu_c, cpu_limit_c);
    let (gpu_text, gpu_alert) = temperature_badge(gpu_c, gpu_limit_c);
    ui.set_cpu_temperature_text(cpu_text.into());
    ui.set_cpu_temperature_alert(cpu_alert);
    ui.set_gpu_temperature_text(gpu_text.into());
    ui.set_gpu_temperature_alert(gpu_alert);
}

fn apply_home_snapshot(ui: &AppWindow, snapshot: home::HomeSnapshot) {
    ui.set_home_greeting(snapshot.greeting.into());
    ui.set_home_identity(snapshot.identity.into());
    ui.set_home_clock(snapshot.clock.into());
    ui.set_home_date(snapshot.date.into());
    ui.set_home_uptime(snapshot.uptime.into());
    ui.set_home_attention(snapshot.attention.into());
}

fn evaluate_attention(
    model: &mut attention::AttentionModel,
    current: &state::DemoState,
    now_ms: u64,
) -> attention::AttentionSummary {
    model.begin_cycle();
    let runtime = current.runtime_telemetry.as_ref();
    let usable_metric = |runtime_metric: Option<state::RuntimeMetric>, fallback: f32| {
        if let Some(runtime_metric) = runtime_metric {
            if current.telemetry_status == state::SnapshotStatus::Fresh {
                runtime_metric.value()
            } else {
                None
            }
        } else if runtime.is_none() && current.telemetry_status == state::SnapshotStatus::Fresh {
            Some(fallback)
        } else {
            None
        }
    };
    let update_metric = |model: &mut attention::AttentionModel,
                         issue_id: &str,
                         source: &str,
                         label: &str,
                         value: Option<f32>| {
        let (severity, condition) = match value {
            Some(value) if value >= 95.0 => (attention::AttentionSeverity::Critical, Some(true)),
            Some(value) if value >= 85.0 => (attention::AttentionSeverity::Warning, Some(true)),
            Some(_) => (attention::AttentionSeverity::Warning, Some(false)),
            None => (attention::AttentionSeverity::Warning, None),
        };
        model.update(
            attention::AttentionSpec::new(
                issue_id,
                source,
                severity,
                label,
                format!("{label} has remained above the attention threshold"),
                attention::AttentionTarget::new("Performance", "Open performance details"),
                2,
            ),
            condition,
            now_ms,
        );
    };
    update_metric(
        model,
        "resource:cpu",
        "telemetry",
        "CPU load high",
        usable_metric(
            runtime.map(|snapshot| snapshot.cpu),
            current.metrics.cpu_percent,
        ),
    );
    update_metric(
        model,
        "resource:memory",
        "telemetry",
        "Memory pressure high",
        usable_metric(
            runtime.map(|snapshot| snapshot.memory),
            current.metrics.memory_percent,
        ),
    );
    update_metric(
        model,
        "resource:gpu",
        "telemetry",
        "GPU load high",
        usable_metric(
            runtime.map(|snapshot| snapshot.gpu),
            current.metrics.gpu_percent,
        ),
    );
    update_metric(
        model,
        "resource:disk",
        "telemetry",
        "Disk usage high",
        usable_metric(
            runtime.map(|snapshot| snapshot.disk),
            current.metrics.disk_percent,
        ),
    );
    model.summary_at(now_ms)
}

fn apply_home_with_attention(
    ui: &AppWindow,
    current: &state::DemoState,
    started: Instant,
    summary: &attention::AttentionSummary,
) {
    let mut snapshot = home::HomeSnapshot::sample(&current.telemetry_status_label(), started);
    snapshot.attention = summary.label.clone();
    apply_home_snapshot(ui, snapshot);
}

fn apply_calendar(ui: &AppWindow, calendar: &home::CalendarModel) {
    let cells = calendar.day_cells();
    ui.set_calendar_title(calendar.title().into());
    ui.set_calendar_selected_text(calendar.selected_label().into());
    ui.set_calendar_day_month_flags(slint::ModelRc::new(slint::VecModel::from_iter(
        cells.iter().map(|cell| cell.current_month),
    )));
    ui.set_calendar_day_today_flags(slint::ModelRc::new(slint::VecModel::from_iter(
        cells.iter().map(|cell| cell.today),
    )));
    ui.set_calendar_day_selected_flags(slint::ModelRc::new(slint::VecModel::from_iter(
        cells.iter().map(|cell| cell.selected),
    )));
    ui.set_calendar_day_labels(slint::ModelRc::new(slint::VecModel::from_iter(
        cells.into_iter().map(|cell| slint::SharedString::from(cell.label)),
    )));
}

fn close_tool_panels(ui: &AppWindow) {
    ui.set_preferences_open(false);
    ui.set_timer_open(false);
    ui.set_todo_open(false);
    ui.set_reminders_open(false);
    ui.set_water_open(false);
    ui.set_notes_open(false);
    ui.set_clipboard_open(false);
    ui.set_calculator_open(false);
    ui.set_terminal_open(false);
    if ui.get_calendar_open() {
        ui.invoke_toggle_calendar();
    }
}

fn apply_todo_state(ui: &AppWindow, list: &todo::TodoList, feedback: &str) {
    let items = list.items().iter().map(|item| TodoItemData {
        title: item.title.clone().into(),
        completed: item.completed,
    });
    ui.set_todo_items(slint::ModelRc::new(slint::VecModel::from_iter(items)));
    let (open, completed) = list.counts();
    ui.set_todo_summary_text(format!("{open} open · {completed} completed").into());
    ui.set_todo_clear_enabled(completed > 0);
    ui.set_todo_feedback_text(feedback.into());
}

fn apply_reminder_state(
    ui: &AppWindow,
    store: &reminders::ReminderStore,
    today: &str,
    now: &str,
    feedback: &str,
) {
    let rows = store.items().iter().map(|reminder| ReminderItemData {
        title: reminder.title.clone().into(),
        when_label: reminders::ReminderStore::reminder_when(reminder, today, now).into(),
        due: !reminder.completed && (reminder.due_date.as_str(), reminder.due_time.as_str()) <= (today, now),
        completed: reminder.completed,
    });
    ui.set_reminder_items(slint::ModelRc::new(slint::VecModel::from_iter(rows)));
    let (due, upcoming, completed) = store.counts(today, now);
    let summary = if completed == 0 {
        format!("{due} due · {upcoming} upcoming")
    } else {
        format!("{due} due · {upcoming} upcoming · {completed} done")
    };
    ui.set_reminder_summary_text(summary.into());
    ui.set_reminder_feedback_text(feedback.into());
    ui.set_reminder_sound_enabled(store.sound_enabled());
    ui.set_reminder_clear_enabled(completed > 0);
    ui.set_reminder_due(due > 0);
}

fn save_reminder_change(store: &reminders::ReminderStore, path: &std::path::Path, success: &str) -> String {
    match store.save_atomic(path) {
        Ok(()) => success.to_string(),
        Err(error) => {
            warn!("reminder save failed: {error}");
            "Reminder changed, but could not be saved".to_string()
        }
    }
}

fn grouped_integer(value: u32) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 { grouped.push(','); }
        grouped.push(character);
    }
    grouped
}

fn apply_water_state(
    ui: &AppWindow,
    tracker: &water::WaterTracker,
    reminder_due: bool,
    feedback: &str,
    now_ms: u64,
) {
    let intake = tracker.total_ml();
    let goal = tracker.goal_ml();
    ui.set_water_intake_text(format!("{} mL", grouped_integer(intake)).into());
    ui.set_water_goal_text(format!("{} mL", grouped_integer(goal)).into());
    ui.set_water_progress_text(format!("{}% of daily goal", intake.saturating_mul(100) / goal).into());
    ui.set_water_progress(tracker.progress());
    let reminder_status = if reminder_due {
        "Time for a drink · log water or snooze".to_string()
    } else {
        tracker.reminder_status(now_ms)
    };
    ui.set_water_reminder_status(reminder_status.into());
    ui.set_water_feedback_text(feedback.into());
    ui.set_water_interval_text(format!("{} minutes", tracker.reminder_interval_minutes()).into());
    ui.set_water_reminders_enabled(tracker.reminders_enabled());
    ui.set_water_sound_enabled(tracker.sound_enabled());
    ui.set_water_reminder_due(reminder_due);
    let rows = tracker.entries().iter().rev().map(|entry| {
        format!("{}  ·  {} mL", entry.time, grouped_integer(entry.amount_ml)).into()
    });
    ui.set_water_log_rows(slint::ModelRc::new(slint::VecModel::from_iter(rows)));
}

fn save_water_change(tracker: &water::WaterTracker, path: &std::path::Path, success: &str) -> String {
    match tracker.save_atomic(path) {
        Ok(()) => success.to_string(),
        Err(error) => {
            warn!("water tracker save failed: {error}");
            "Water changed, but could not be saved".to_string()
        }
    }
}

fn record_water(
    tracker: &mut water::WaterTracker,
    path: &std::path::Path,
    reminder_due: &mut bool,
    amount_ml: u32,
    now_ms: u64,
) -> String {
    match tracker.log(amount_ml, &home::local_time_label(), now_ms) {
        Ok(()) => {
            *reminder_due = false;
            save_water_change(tracker, path, &format!("Logged {} mL", grouped_integer(amount_ml)))
        }
        Err(message) => message.to_string(),
    }
}

fn update_calculator_preview(ui: &AppWindow, expression: &str) {
    if expression.trim().is_empty() {
        ui.set_calculator_result_text("0".into());
        ui.set_calculator_status_text("Ready".into());
        return;
    }
    match calculator::evaluate(expression) {
        Ok(value) => {
            ui.set_calculator_result_text(calculator::format_result(value).into());
            ui.set_calculator_status_text("Ready".into());
        }
        Err(message) => {
            ui.set_calculator_result_text("—".into());
            ui.set_calculator_status_text(message.into());
        }
    }
}

fn apply_clipboard_state(
    ui: &AppWindow,
    history: &clipboard::ClipboardHistory,
    query: &str,
    status: &str,
    capture_enabled: bool,
) {
    let needle = query.trim().to_lowercase();
    let all_entries = history.entries();
    let selected_index = usize::try_from(ui.get_clipboard_selected_index()).ok();
    if selected_index.is_some_and(|index| index >= all_entries.len()) {
        ui.set_clipboard_selected_index(-1);
    }
    let entries: Vec<_> = all_entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| needle.is_empty() || entry.text.to_lowercase().contains(&needle))
        .map(|(index, entry)| ClipboardItemData {
            index: index as i32,
            preview: clipboard::preview(&entry.text).into(),
            detail: format!(
                "{} characters · {}{}",
                entry.text.chars().count(),
                clipboard::captured_at_label(entry.captured_unix_ms),
                if entry.pinned { " · pinned" } else { "" },
            )
            .into(),
            pinned: entry.pinned,
            selected: selected_index == Some(index),
        })
        .collect();
    let visible_entries = entries.len();
    ui.set_clipboard_items(slint::ModelRc::new(slint::VecModel::from_iter(entries)));
    ui.set_clipboard_count_text(if needle.is_empty() {
        format!("{} items", all_entries.len()).into()
    } else {
        format!("{} of {} items", visible_entries, all_entries.len()).into()
    });
    ui.set_clipboard_can_clear(!all_entries.is_empty());
    ui.set_clipboard_status_text(status.into());
    ui.set_clipboard_capture_enabled(capture_enabled);
}

fn clipboard_capture_status(enabled: bool) -> &'static str {
    if enabled {
        "Capture on · text only · kept in memory until the app exits"
    } else {
        "Capture paused · existing clips remain until cleared or app exit"
    }
}

#[derive(Default)]
struct ClipboardBaseline(Option<Option<String>>);

impl ClipboardBaseline {
    fn reset(&mut self, enabled: bool) {
        // A busy clipboard leaves the baseline uninitialized. The first successful read
        // then seeds it without collecting content from before launch or while paused.
        self.0 = if enabled { clipboard::read_text().ok() } else { None };
    }

    fn read_change(
        &mut self,
        enabled: bool,
        read_text: impl FnOnce() -> Result<Option<String>, ()>,
    ) -> Result<Option<String>, ()> {
        if !enabled {
            return Ok(None);
        }
        let current = read_text()?;
        match &self.0 {
            Some(previous) if previous == &current => Ok(None),
            Some(_) => {
                self.0 = Some(current.clone());
                Ok(current)
            }
            None => {
                self.0 = Some(current);
                Ok(None)
            }
        }
    }
}

fn save_todo_change(list: &todo::TodoList, path: &std::path::Path, success: &str) -> String {
    match list.save_atomic(path) {
        Ok(()) => success.to_string(),
        Err(error) => {
            warn!("To do list save failed: {error}");
            format!("Could not save tasks: {error}")
        }
    }
}

fn note_list_items(
    store: &notes::NotesStore,
    selected: Option<usize>,
    query: &str,
) -> Vec<NoteItemData> {
    let query = query.trim().to_lowercase();
    let mut matches: Vec<_> = store
        .notes()
        .iter()
        .enumerate()
        .filter(|(_, note)| {
            query.is_empty()
                || note.title.to_lowercase().contains(&query)
                || note.body.to_lowercase().contains(&query)
        })
        .collect();
    matches.sort_by_key(|(_, note)| (!note.pinned, std::cmp::Reverse(note.modified_unix_ms)));
    matches
        .into_iter()
        .map(|(index, note)| {
            let raw_preview = notes::preview(note);
            let mut preview: String = raw_preview.chars().take(88).collect();
            if raw_preview.chars().count() > 88 {
                preview.push('…');
            }
            NoteItemData {
                index: index as i32,
                title: notes::display_title(note).into(),
                preview: preview.into(),
                selected: selected == Some(index),
                pinned: note.pinned,
            }
        })
        .collect()
}

fn notes_preview_markdown_source(markdown: &str) -> String {
    let mut rendered_lines = Vec::new();
    let mut fence: Option<(char, usize)> = None;

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        let fence_marker = ['`', '~'].into_iter().find_map(|marker| {
            let count = trimmed.chars().take_while(|character| *character == marker).count();
            (count >= 3).then_some((marker, count))
        });

        if let Some((marker, count)) = fence_marker {
            match fence {
                None => {
                    fence = Some((marker, count));
                    continue;
                }
                Some((active_marker, active_count))
                    if marker == active_marker && count >= active_count =>
                {
                    fence = None;
                    continue;
                }
                Some(_) => {}
            }
        }

        if fence.is_some() {
            rendered_lines.push(if line.trim().is_empty() {
                String::new()
            } else {
                markdown_inline_code(line.trim())
            });
            continue;
        }

        let indent_length = line.len() - trimmed.len();
        let indent = &line[..indent_length];

        let heading_level = trimmed.bytes().take_while(|byte| *byte == b'#').count();
        if (1..=6).contains(&heading_level)
            && trimmed.as_bytes().get(heading_level) == Some(&b' ')
        {
            let mut heading = trimmed[heading_level..].trim();
            while heading.ends_with('#') {
                heading = heading[..heading.len() - 1].trim_end();
            }
            rendered_lines.push(if heading.is_empty() {
                String::new()
            } else {
                format!("{indent}**{}**", strip_markdown_images(heading))
            });
            continue;
        }

        if let Some(task) = normalize_markdown_task(trimmed) {
            rendered_lines.push(format!("{indent}{task}"));
            continue;
        }

        if let Some(quote) = trimmed.strip_prefix("> ").or_else(|| trimmed.strip_prefix('>')) {
            rendered_lines.push(format!("{indent}▏ {}", strip_markdown_images(quote.trim_start())));
            continue;
        }

        if is_markdown_rule(trimmed) {
            rendered_lines.push("────────────────".to_string());
            continue;
        }

        if trimmed.contains('|') && (trimmed.starts_with('|') || trimmed.ends_with('|')) {
            let cells: Vec<_> = trimmed
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect();
            let separator_row = !cells.is_empty()
                && cells.iter().all(|cell| {
                    !cell.is_empty()
                        && cell.chars().all(|character| matches!(character, ':' | '-' | ' '))
                });
            rendered_lines.push(if separator_row {
                String::new()
            } else {
                cells.join("   ·   ")
            });
            continue;
        }

        rendered_lines.push(strip_markdown_images(line));
    }

    rendered_lines.join("\n")
}

fn normalize_markdown_task(line: &str) -> Option<String> {
    for marker in ['-', '*', '+'] {
        for (source_state, rendered_state) in [("[ ]", "☐"), ("[x]", "☑"), ("[X]", "☑")] {
            let prefix = format!("{marker} {source_state}");
            if let Some(rest) = line.strip_prefix(&prefix) {
                if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                    return Some(format!("- {rendered_state}{rest}"));
                }
            }
        }
    }
    None
}

fn is_markdown_rule(line: &str) -> bool {
    let mut characters = line.chars().filter(|character| !character.is_whitespace());
    let Some(marker) = characters.next() else { return false };
    matches!(marker, '-' | '*' | '_')
        && characters.clone().count() >= 2
        && characters.all(|character| character == marker)
}

fn markdown_inline_code(text: &str) -> String {
    let mut longest_run = 0;
    let mut current_run = 0;
    for character in text.chars() {
        if character == '`' {
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let delimiter = "`".repeat(longest_run + 1);
    format!("{delimiter} {text} {delimiter}")
}

fn strip_markdown_images(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut cursor = 0;

    while let Some(relative_start) = line[cursor..].find("![") {
        let start = cursor + relative_start;
        output.push_str(&line[cursor..start]);
        let alt_start = start + 2;
        let Some(relative_close) = line[alt_start..].find("](") else {
            output.push_str("![");
            cursor = alt_start;
            continue;
        };
        let alt_end = alt_start + relative_close;
        let destination_start = alt_end + 2;
        let Some(relative_destination_end) = line[destination_start..].find(')') else {
            output.push_str("![");
            cursor = alt_start;
            continue;
        };
        output.push_str(&line[alt_start..alt_end]);
        cursor = destination_start + relative_destination_end + 1;
    }

    output.push_str(&line[cursor..]);
    output
}

fn render_notes_markdown(markdown: &str) -> slint::StyledText {
    let preview_source = notes_preview_markdown_source(markdown);
    slint::StyledText::from_markdown(&preview_source)
        .unwrap_or_else(|_| slint::StyledText::from_plain_text(&preview_source))
}

fn apply_notes_list(
    ui: &AppWindow,
    store: &notes::NotesStore,
    selected: Option<usize>,
    query: &str,
) {
    ui.set_notes_items(slint::ModelRc::new(slint::VecModel::from_iter(
        note_list_items(store, selected, query),
    )));
}

fn apply_notes_state(
    ui: &AppWindow,
    store: &notes::NotesStore,
    requested_selection: Option<usize>,
    query: &str,
    status: &str,
) -> Option<usize> {
    let initial_items = note_list_items(store, requested_selection, query);
    let selected = requested_selection
        .filter(|index| initial_items.iter().any(|item| item.index == *index as i32))
        .or_else(|| initial_items.first().and_then(|item| usize::try_from(item.index).ok()));
    let items = note_list_items(store, selected, query);
    ui.set_notes_items(slint::ModelRc::new(slint::VecModel::from_iter(items)));
    ui.set_notes_selected_index(selected.map_or(-1, |index| index as i32));
    ui.set_notes_has_selection(selected.is_some());
    ui.set_notes_save_status_text(status.into());
    if let Some(index) = selected {
        if let Some(note) = store.notes().get(index) {
            ui.set_notes_title_text(note.title.clone().into());
            ui.set_notes_body_text(note.body.clone().into());
            ui.set_notes_rendered_body(render_notes_markdown(&note.body));
            ui.set_notes_selected_pinned(note.pinned);
            ui.set_notes_word_count_text(format!("{} words", notes::word_count(&note.body)).into());
        }
    } else {
        ui.set_notes_title_text("".into());
        ui.set_notes_body_text("".into());
        ui.set_notes_rendered_body(slint::StyledText::from_plain_text(""));
        ui.set_notes_selected_pinned(false);
        ui.set_notes_word_count_text("0 words".into());
    }
    selected
}

fn save_notes_change(store: &notes::NotesStore, path: &std::path::Path) -> Result<(), String> {
    match store.save_atomic(path) {
        Ok(()) => Ok(()),
        Err(error) => {
            warn!("Notes save failed: {error}");
            Err(format!("Could not save notes: {error}"))
        }
    }
}

fn persist_notes_now(
    store: &Rc<RefCell<notes::NotesStore>>,
    path: &std::path::Path,
    dirty: &Rc<RefCell<bool>>,
) -> String {
    *dirty.borrow_mut() = true;
    match save_notes_change(&store.borrow(), path) {
        Ok(()) => {
            *dirty.borrow_mut() = false;
            "Saved locally".to_string()
        }
        Err(error) => error,
    }
}
fn flush_pending_notes(
    store: &Rc<RefCell<notes::NotesStore>>,
    path: &std::path::Path,
    dirty: &Rc<RefCell<bool>>,
    clock: &Timer,
) -> String {
    clock.stop();
    if !*dirty.borrow() {
        return "Saved locally".to_string();
    }
    match save_notes_change(&store.borrow(), path) {
        Ok(()) => {
            *dirty.borrow_mut() = false;
            "Saved locally".to_string()
        }
        Err(error) => error,
    }
}
fn schedule_notes_autosave(
    weak: slint::Weak<AppWindow>,
    store: Rc<RefCell<notes::NotesStore>>,
    path: PathBuf,
    selected: Rc<RefCell<Option<usize>>>,
    query: Rc<RefCell<String>>,
    dirty: Rc<RefCell<bool>>,
    clock: &Timer,
) {
    clock.start(TimerMode::SingleShot, Duration::from_millis(650), move || {
        match save_notes_change(&store.borrow(), &path) {
            Ok(()) => {
                *dirty.borrow_mut() = false;
                if let Some(ui) = weak.upgrade() {
                    ui.set_notes_save_status_text("Saved locally".into());
                    apply_notes_list(
                        &ui,
                        &store.borrow(),
                        *selected.borrow(),
                        query.borrow().as_str(),
                    );
                }
            }
            Err(error) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_notes_save_status_text(error.into());
                }
            }
        }
    });
}
fn activity_chart_path(values: &[f32]) -> String {
    let count = values.len();
    if count == 0 {
        return String::new();
    }
    let step = 1000.0_f32 / count as f32;
    let gap = 3.0_f32;
    let mut path = String::new();
    for (index, level) in values.iter().copied().enumerate() {
        if !level.is_finite() || level < 0.0 {
            continue;
        }
        let height = level.clamp(0.0, 1.0) * 100.0;
        let left = index as f32 * step + gap * 0.5;
        let right = ((index + 1) as f32 * step - gap * 0.5).max(left + 0.5);
        let top = 100.0 - height;
        use std::fmt::Write as _;
        let _ = write!(
            path,
            "M{left:.2} {top:.2}H{right:.2}V100H{left:.2}Z"
        );
    }
    path
}

fn apply_activity_summary(ui: &AppWindow, summary: &activity::ActivitySummary) {
    ui.set_activity_cpu_path(activity_chart_path(&summary.cpu_levels).into());
    ui.set_activity_memory_path(activity_chart_path(&summary.memory_levels).into());
    ui.set_activity_gpu_path(activity_chart_path(&summary.gpu_levels).into());
    ui.set_activity_disk_path(activity_chart_path(&summary.disk_levels).into());
    ui.set_activity_network_path(activity_chart_path(&summary.network_levels).into());
    ui.set_activity_network_download_path(activity_chart_path(&summary.network_download_levels).into());
    ui.set_activity_network_upload_path(activity_chart_path(&summary.network_upload_levels).into());
    ui.set_activity_disk_io_path(activity_chart_path(&summary.disk_io_levels).into());
    ui.set_activity_network_text(summary.network_text.clone().into());
    ui.set_activity_network_download_text(summary.network_download_text.clone().into());
    ui.set_activity_network_upload_text(summary.network_upload_text.clone().into());
    ui.set_activity_disk_io_text(summary.disk_io_text.clone().into());
    ui.set_home_activity_text(summary.summary_text.clone().into());
}

fn apply_drive_rows(ui: &AppWindow, drives: &[darkboard_poc::drive::DriveInfo]) {
    let model = slint::VecModel::from_iter(
        darkboard_poc::drive::rows(drives)
            .into_iter()
            .map(slint::SharedString::from),
    );
    ui.set_drive_rows(slint::ModelRc::new(model));
    let progress_model = slint::VecModel::from_iter(darkboard_poc::drive::progress_ratios(drives));
    ui.set_drive_progresses(slint::ModelRc::new(progress_model));
    ui.set_drive_status_text(darkboard_poc::drive::status_label(drives).into());
}

fn apply_weather_snapshot(ui: &AppWindow, snapshot: &weather::WeatherSnapshot) {
    apply_weather_status(ui, snapshot);
    ui.set_weather_location_text(snapshot.location.clone().into());
    ui.set_weather_temperature_text(snapshot.temperature_label(snapshot.units).into());
    ui.set_weather_condition_icon(snapshot.condition_glyph_key().into());
    ui.set_weather_condition_text(snapshot.condition.clone().into());
    ui.set_weather_range_text(snapshot.range_label(snapshot.units).into());
    ui.set_weather_details_text(snapshot.details_label(snapshot.units).into());
    ui.set_weather_rain_summary_text(snapshot.peak_rain_label().into());
    ui.set_weather_feelslike_text(snapshot.feels_like_label(snapshot.units).into());
    ui.set_weather_humidity_text(snapshot.humidity_label().into());
    ui.set_weather_wind_text(snapshot.wind_label(snapshot.units).into());
    ui.set_weather_precipitation_text(snapshot.peak_rain_value_label().into());
    ui.set_weather_uv_text(snapshot.uv_label().into());
    ui.set_weather_pressure_text(snapshot.pressure_label().into());
    ui.set_weather_cloud_text(snapshot.cloud_cover_label().into());
    ui.set_weather_sun_text(snapshot.sun_times_label().into());
    ui.set_weather_units_text(snapshot.units.label().into());
    let forecast_rows = snapshot.forecast_rows();
    let forecast_model =
        slint::VecModel::from_iter(forecast_rows.iter().cloned().map(slint::SharedString::from));
    ui.set_weather_forecast_rows(slint::ModelRc::new(forecast_model));
    ui.set_weather_forecast_days(slint::ModelRc::new(slint::VecModel::from_iter(
        snapshot
            .forecast_day_labels()
            .into_iter()
            .map(slint::SharedString::from),
    )));
    ui.set_weather_forecast_icons(slint::ModelRc::new(slint::VecModel::from_iter(
        snapshot
            .forecast_icons()
            .into_iter()
            .map(slint::SharedString::from),
    )));
    ui.set_weather_forecast_conditions(slint::ModelRc::new(slint::VecModel::from_iter(
        snapshot
            .forecast_conditions()
            .into_iter()
            .map(slint::SharedString::from),
    )));
    ui.set_weather_forecast_temperatures(slint::ModelRc::new(slint::VecModel::from_iter(
        snapshot
            .forecast_ranges()
            .into_iter()
            .map(slint::SharedString::from),
    )));
    ui.set_weather_forecast_details(slint::ModelRc::new(slint::VecModel::from_iter(
        snapshot
            .forecast_details()
            .into_iter()
            .map(slint::SharedString::from),
    )));
    let compact_forecast_model = slint::VecModel::from_iter(
        snapshot
            .compact_forecast_rows()
            .into_iter()
            .map(slint::SharedString::from),
    );
    ui.set_home_weather_forecast_rows(slint::ModelRc::new(compact_forecast_model));
    ui.set_home_weather_forecast_dates(weather_string_model(
        snapshot.compact_forecast_dates(),
    ));
    ui.set_home_weather_forecast_icons(weather_string_model(
        snapshot.forecast_icons().into_iter().take(5).collect(),
    ));
    ui.set_home_weather_forecast_ranges(weather_string_model(
        snapshot.compact_forecast_ranges(),
    ));
    let hourly_model = slint::VecModel::from_iter(
        snapshot
            .hourly_rows()
            .into_iter()
            .map(slint::SharedString::from),
    );
    ui.set_weather_hourly_rows(slint::ModelRc::new(hourly_model));
    let hourly_times = snapshot.hourly_times();
    let hourly_icons = snapshot.hourly_icons();
    let hourly_temperatures = snapshot.hourly_temperatures();
    let hourly_rain = snapshot.hourly_rain();
    let hourly_wind = snapshot.hourly_wind();
    let split_index = hourly_times.len().min(6);
    let first_hours = |rows: &[String]| rows[..split_index].to_vec();
    let later_hours = |rows: &[String]| rows[split_index..].to_vec();
    ui.set_weather_hourly_times(weather_string_model(first_hours(&hourly_times)));
    ui.set_weather_hourly_icons(weather_string_model(first_hours(&hourly_icons)));
    ui.set_weather_hourly_temperatures(weather_string_model(first_hours(&hourly_temperatures)));
    ui.set_weather_hourly_rain(weather_string_model(first_hours(&hourly_rain)));
    ui.set_weather_hourly_wind(weather_string_model(first_hours(&hourly_wind)));
    ui.set_weather_hourly_next_times(weather_string_model(later_hours(&hourly_times)));
    ui.set_weather_hourly_next_icons(weather_string_model(later_hours(&hourly_icons)));
    ui.set_weather_hourly_next_temperatures(weather_string_model(later_hours(
        &hourly_temperatures,
    )));
    ui.set_weather_hourly_next_rain(weather_string_model(later_hours(&hourly_rain)));
    ui.set_weather_hourly_next_wind(weather_string_model(later_hours(&hourly_wind)));
}

fn apply_weather_status(ui: &AppWindow, snapshot: &weather::WeatherSnapshot) {
    ui.set_weather_status_text(snapshot.status_label().into());
    ui.set_weather_context_available(snapshot.context_available());
    ui.set_home_weather_text(
        format!(
            "Weather · {} · {}",
            snapshot.status_label(),
            snapshot.temperature_label(snapshot.units)
        )
        .into(),
    );
}

#[cfg(all(feature = "weather-live", windows))]
fn apply_weather_search_results(ui: &AppWindow, candidates: &[weather::WeatherLocationCandidate]) {
    ui.set_weather_search_rows(weather_string_model(
        candidates.iter().map(|candidate| candidate.label()).collect(),
    ));
    ui.set_weather_search_inputs(weather_string_model(
        (0..candidates.len()).map(|index| index.to_string()).collect(),
    ));
    ui.set_weather_search_status(if candidates.is_empty() {
        "Weather search · no matches. Try a city and country name.".into()
    } else {
        format!(
            "Weather search · {} match(es) · select one to save and load",
            candidates.len()
        )
        .into()
    });
}

struct WeatherUiState {
    cache_path: PathBuf,
    location: Option<weather::WeatherLocation>,
    snapshot: weather::WeatherSnapshot,
    search_results: Vec<weather::WeatherLocationCandidate>,
    #[cfg(all(feature = "weather-live", windows))]
    worker: Option<darkboard_poc::weather_live::WeatherWorker>,
    #[cfg(all(feature = "weather-live", windows))]
    refresh: darkboard_poc::weather_live::WeatherRefresh,
}

impl WeatherUiState {
    fn units(&self) -> weather::WeatherUnits {
        self.location
            .as_ref()
            .map(|location| location.units)
            .unwrap_or_default()
    }

    fn location_from_input(&self, input: &str) -> Result<weather::WeatherLocation, String> {
        let mut location = weather::parse_location_input(input)?;
        if let Some(saved) = &self.location {
            let coordinates = (location.latitude, location.longitude);
            let shown = weather::parse_location_input(&weather::location_input(saved));
            if coordinates == (saved.latitude, saved.longitude)
                || shown.is_ok_and(|shown| coordinates == (shown.latitude, shown.longitude))
            {
                return Ok(weather::WeatherLocation {
                    name: location.name,
                    ..saved.clone()
                });
            }
            location.units = saved.units;
        }
        Ok(location)
    }

    fn save_selection(
        &mut self,
        ui: &AppWindow,
        location: weather::WeatherLocation,
    ) -> std::io::Result<()> {
        #[cfg(all(feature = "weather-live", windows))]
        if let Some(worker) = self.worker.as_ref() {
            worker.select_location(&location)?;
        } else {
            weather::save_location(&self.cache_path, &location)?;
        }
        #[cfg(not(all(feature = "weather-live", windows)))]
        weather::save_location(&self.cache_path, &location)?;

        #[cfg(all(feature = "weather-live", windows))]
        self.refresh.request_now(Instant::now());
        self.search_results.clear();
        clear_weather_search_results(ui);
        ui.set_weather_location_input(weather::location_input(&location).into());
        ui.set_weather_location_coordinates_text(location.coordinates_label().into());
        self.location = Some(location);
        self.snapshot = weather::load_cached(
            &self.cache_path,
            weather::now_ms(),
            weather::REFRESH_INTERVAL_MS,
        );
        apply_weather_snapshot(ui, &self.snapshot);
        Ok(())
    }
}

fn clear_weather_search_results(ui: &AppWindow) {
    ui.set_weather_search_rows(weather_string_model(Vec::new()));
    ui.set_weather_search_inputs(weather_string_model(Vec::new()));
    ui.set_weather_search_status("".into());
    ui.set_weather_search_reset_request(
        ui.get_weather_search_reset_request().wrapping_add(1),
    );
}

fn apply_media_snapshot(
    ui: &AppWindow,
    snapshot: &media::MediaSnapshot,
    artwork_cache: &mut MediaArtworkCache,
) {
    let artwork_key = media_artwork_key(snapshot.session.as_ref());
    if artwork_cache.key != artwork_key {
        artwork_cache.key = artwork_key;
        artwork_cache.image = snapshot
            .session
            .as_ref()
            .and_then(|session| {
                session
                    .artwork_rgba
                    .as_ref()
                    .map(|artwork| {
                        let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                            artwork.rgba8.as_slice(),
                            artwork.width,
                            artwork.height,
                        );
                        slint::Image::from_rgba8(pixels)
                    })
                    .or_else(|| {
                        session
                            .artwork_bytes
                            .as_deref()
                            .and_then(|bytes| slint::Image::load_from_data(bytes, None).ok())
                    })
            })
            .unwrap_or_default();
    }
    ui.set_media_artwork(artwork_cache.image.clone());
    ui.set_media_has_artwork(artwork_cache.image.size().width > 0);
    ui.set_media_playback_kind(snapshot.session.as_ref().map_or(0, |session| session.playback_kind as i32));
    let capabilities = snapshot.capabilities();
    let (position_secs, duration_secs) = snapshot
        .session
        .as_ref()
        .map(|session| {
            let position = if session.position_secs.is_finite() {
                session.position_secs.max(0.0)
            } else {
                0.0
            };
            let duration = session
                .duration_secs
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(0.0);
            let position = if duration > 0.0 {
                position.min(duration)
            } else {
                position
            };
            (position, duration)
        })
        .unwrap_or((0.0, 0.0));
    let musicbee_timeline_missing = snapshot
        .session
        .as_ref()
        .is_some_and(|session| session.is_musicbee())
        && (!capabilities.can_seek || duration_secs <= 0.0);
    let status_text = if musicbee_timeline_missing {
        "MusicBee · timeline/seek unavailable; check the mb_MediaControl plugin".to_string()
    } else {
        snapshot.status_label()
    };
    ui.set_media_status_text(status_text.into());
    ui.set_media_playing(
        snapshot
            .session
            .as_ref()
            .is_some_and(|session| session.status.is_playing()),
    );
    ui.set_media_title_text(snapshot.title_label().into());
    ui.set_media_artist_text(snapshot.artist_label().into());
    ui.set_media_album_text(snapshot.album_label().into());
    ui.set_media_source_text(snapshot.source_label().into());
    ui.set_media_position_text(snapshot.position_label().into());
    ui.set_media_session_id_text(
        snapshot
            .session
            .as_ref()
            .map(|session| session.session_id.clone())
            .unwrap_or_default()
            .into(),
    );
    ui.set_media_position_value(position_secs as f32);
    ui.set_media_duration_value(duration_secs as f32);
    ui.set_media_shuffle_text(snapshot.shuffle_label().into());
    ui.set_media_repeat_text(snapshot.repeat_label().into());
    // Some players expose a working transport but leave GSMTC capability bits unset.
    // Keep the controls actionable for a selected session and let the provider report
    // a rejected command back to the user.
    let has_session = snapshot.session.is_some();
    ui.set_media_can_previous(capabilities.can_previous || has_session);
    ui.set_media_can_play_pause(capabilities.can_play_pause() || has_session);
    ui.set_media_can_next(capabilities.can_next || has_session);
    ui.set_media_can_shuffle(capabilities.can_shuffle || has_session);
    ui.set_media_can_repeat(capabilities.can_repeat || has_session);
    ui.set_media_can_seek(capabilities.can_seek && duration_secs > 0.0);
    ui.set_home_media_text(
        format!(
            "Media · {} · {}",
            snapshot.status_label(),
            snapshot.title_label()
        )
        .into(),
    );
}

fn apply_media_history(ui: &AppWindow, history: &media::MediaHistory) {
    let entries = if history.items().is_empty() {
        vec![MediaHistoryEntry {
            label: "No listening history yet".into(),
            youtube_video_id: "".into(),
            history_index: -1,
            can_resolve: false,
        }]
    } else {
        history
            .items()
            .iter()
            .enumerate()
            .map(|(index, item)| MediaHistoryEntry {
                label: item.label().into(),
                youtube_video_id: item.youtube_video_id.clone().unwrap_or_default().into(),
                history_index: index as i32,
                can_resolve: media_history_can_resolve(item),
            })
            .collect()
    };
    let model = slint::VecModel::from(entries);
    ui.set_media_history_rows(slint::ModelRc::new(model));
}

#[cfg(all(windows, feature = "media-live"))]
fn media_history_can_resolve(item: &media::MediaHistoryItem) -> bool {
    !item.title.trim().is_empty()
        && item.last_seen_ms > 0
        && darkboard_poc::browser_history::supports_source_app_id(&item.app_id)
}

#[cfg(not(all(windows, feature = "media-live")))]
fn media_history_can_resolve(_item: &media::MediaHistoryItem) -> bool { false }

fn lock_media_history(history: &Arc<Mutex<media::MediaHistory>>) -> MutexGuard<'_, media::MediaHistory> {
    history.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn apply_audio_snapshot(ui: &AppWindow, snapshot: &darkboard_poc::audio::AudioSnapshot) {
    ui.set_audio_status_text(snapshot.status_label().into());
    ui.set_audio_volume_text(snapshot.volume_label().into());
    ui.set_audio_mute_text(snapshot.mute_label().into());
    ui.set_audio_volume_value(snapshot.volume_percent.unwrap_or_default() as f32);
    ui.set_audio_available(snapshot.is_available());
}

fn publish_sound_preferences(ui: &AppWindow, p: &SoundPreferences) {
    ui.set_sound_master(p.master_enabled());
    ui.set_sound_reminders(p.is_enabled(SoundEvent::Reminder));
    ui.set_sound_water(p.is_enabled(SoundEvent::WaterReminder));
    ui.set_sound_timer(p.is_enabled(SoundEvent::Timer));
    ui.set_sound_ai_approval(p.is_enabled(SoundEvent::AiApproval));
    ui.set_sound_ai_completion(p.is_enabled(SoundEvent::AiCompletion));
    ui.set_sound_ai_error(p.is_enabled(SoundEvent::AiError));
    ui.set_sound_system_alerts(p.is_enabled(SoundEvent::SystemAlert));
    ui.set_sound_home_lab(p.is_enabled(SoundEvent::HomeLab));
}

fn thermal_status_label(cpu_c: Option<f32>, gpu_c: Option<f32>) -> String {
    let status = |value: Option<f32>| {
        if value.is_some_and(|value| value.is_finite() && (-10.0..150.0).contains(&value)) {
            "ready"
        } else {
            "unavailable"
        }
    };
    format!(
        "Temperature feeds · CPU {} (HWiNFO/Afterburner) · GPU {} (HWiNFO/NVIDIA/Windows)",
        status(cpu_c),
        status(gpu_c)
    )
}

fn lab_checked_at_label(
    result: Option<&lab::LabServiceSnapshot>,
    internal: bool,
) -> String {
    if internal {
        return "No live check".to_string();
    }
    let Some(checked_at_ms) = result.and_then(|result| result.checked_at_ms) else {
        return "Not checked yet".to_string();
    };
    let age_seconds = weather::now_ms().saturating_sub(checked_at_ms) / 1_000;
    if age_seconds < 60 {
        "Checked just now".to_string()
    } else if age_seconds < 3_600 {
        format!("Checked {} min ago", age_seconds / 60)
    } else if age_seconds < 86_400 {
        format!("Checked {} hr ago", age_seconds / 3_600)
    } else {
        format!("Checked {} days ago", age_seconds / 86_400)
    }
}

fn lab_service_id_for_name(config: &lab::LabConfig, name: &str) -> String {
    let mut base = name
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    while base.contains("--") {
        base = base.replace("--", "-");
    }
    base = base.trim_matches('-').chars().take(48).collect();
    if base.is_empty() {
        base = "service".to_string();
    }

    for suffix in 1..=lab::MAX_SERVICES + 1 {
        let candidate = if suffix == 1 {
            base.clone()
        } else {
            format!("{base}-{suffix}")
        };
        if !config.services.iter().any(|service| service.id == candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", config.services.len() + 1)
}

fn prepare_lab_service_editor(ui: &AppWindow, service: Option<&lab::LabService>) {
    ui.set_lab_editor_open(true);
    ui.set_lab_editor_editing(service.is_some());
    ui.set_lab_delete_confirming(false);
    ui.set_lab_editor_error("".into());
    if let Some(service) = service {
        ui.set_lab_editor_id(service.id.clone().into());
        ui.set_lab_editor_name(service.name.clone().into());
        ui.set_lab_editor_category(service.category.clone().into());
        ui.set_lab_editor_description(service.description.clone().into());
        ui.set_lab_editor_ports(service.ports.clone().into());
        ui.set_lab_editor_url(service.url.clone().into());
        ui.set_lab_editor_health_url(service.health_url.clone().into());
        ui.set_lab_editor_kind(
            match service.kind {
                lab::ProbeKind::Http => "http",
                lab::ProbeKind::Tcp => "tcp",
                lab::ProbeKind::Ollama => "ollama",
                lab::ProbeKind::Manual => "manual",
            }
            .into(),
        );
    } else {
        ui.set_lab_editor_id("".into());
        ui.set_lab_editor_name("".into());
        ui.set_lab_editor_category("".into());
        ui.set_lab_editor_description("".into());
        ui.set_lab_editor_ports("".into());
        ui.set_lab_editor_url("".into());
        ui.set_lab_editor_health_url("".into());
        ui.set_lab_editor_kind("http".into());
    }
}

fn persist_lab_config(
    ui: &AppWindow,
    config_state: &Rc<RefCell<lab::LabConfig>>,
    snapshot_state: &Rc<RefCell<Option<lab::LabSnapshot>>>,
    config: lab::LabConfig,
    feedback: &str,
) -> Result<(), String> {
    config
        .save_atomic(&lab::config_path())
        .map_err(|error| format!("Could not save Home Lab configuration: {error}"))?;
    let snapshot = if config.services.is_empty() {
        lab::LabSnapshot::unconfigured()
    } else {
        lab::LabSnapshot::pending(&config.services)
    };
    *config_state.borrow_mut() = config.clone();
    *snapshot_state.borrow_mut() = Some(snapshot.clone());
    ui.set_lab_checking_service_id("".into());
    apply_lab_snapshot(ui, &snapshot, &config);
    ui.set_lab_action_feedback(feedback.into());
    Ok(())
}

fn apply_lab_snapshot(ui: &AppWindow, snapshot: &lab::LabSnapshot, config: &lab::LabConfig) {
    let checked_count = snapshot
        .services
        .iter()
        .filter(|service| {
            service.service.kind != lab::ProbeKind::Manual
                && !matches!(
                    service.status,
                    lab::LabStatus::Unconfigured | lab::LabStatus::Pending
                )
        })
        .count();
    let online_count = snapshot
        .services
        .iter()
        .filter(|service| service.status == lab::LabStatus::Online)
        .count();
    let internal_count = config
        .services
        .iter()
        .filter(|service| service.kind == lab::ProbeKind::Manual)
        .count();
    let endpoint_count = config.services.len().saturating_sub(internal_count);
    let has_probe_results = checked_count > 0;
    let is_checking = snapshot.status == lab::LabStatus::Pending;

    ui.set_lab_title_text(config.title.clone().into());
    ui.set_lab_subtitle_text(config.subtitle.clone().into());
    ui.set_lab_status_text(snapshot.status_label().into());
    let summary = if is_checking {
        format!("Checking {endpoint_count} endpoints · {internal_count} internal only")
    } else if has_probe_results {
        format!("{online_count}/{endpoint_count} reachable · {internal_count} internal only")
    } else {
        format!("{endpoint_count} endpoints · {internal_count} internal only")
    };
    ui.set_lab_summary_text(summary.into());
    ui.set_lab_checked_text(snapshot.checked_at.clone().into());
    ui.set_lab_has_services(!config.services.is_empty());
    ui.set_lab_total_count_text(config.services.len().to_string().into());
    ui.set_lab_internal_count_text(internal_count.to_string().into());
    let interval_secs = config.interval_ms / 1_000;
    let cadence = if interval_secs % 60 == 0 {
        format!("{}m probe interval", interval_secs / 60)
    } else {
        format!("{}s probe interval", interval_secs)
    };
    ui.set_lab_cadence_text(cadence.into());
    if is_checking {
        ui.set_lab_online_count_text(format!("— / {endpoint_count}").into());
        ui.set_lab_issue_count_text("Checking".into());
    } else if has_probe_results {
        let issue_count = checked_count.saturating_sub(online_count);
        ui.set_lab_online_count_text(format!("{online_count} / {endpoint_count}").into());
        ui.set_lab_issue_count_text(issue_count.to_string().into());
    } else {
        ui.set_lab_online_count_text("—".into());
        ui.set_lab_issue_count_text("Not checked".into());
    }
    ui.set_home_services_text(format!("{} · {}", snapshot.status_label(), snapshot.summary).into());

    let filter = lab::LabServiceFilter::parse(ui.get_lab_filter_mode().as_str());
    let query = ui.get_lab_search_text().to_string();
    let cards = config.services.iter().filter_map(|service| {
        let result = snapshot
            .services
            .iter()
            .find(|result| result.service.id == service.id);
        if !lab::service_matches_filter(service, result, filter, &query) {
            return None;
        }
        let internal = service.kind == lab::ProbeKind::Manual;
        let live_state = result.map_or_else(
            || {
                if internal {
                    "INTERNAL ONLY"
                } else if is_checking {
                    "CHECKING"
                } else {
                    "NOT CHECKED"
                }
            },
            |result| {
                if result.status == lab::LabStatus::Unconfigured {
                    "INTERNAL ONLY"
                } else {
                    match result.status {
                        lab::LabStatus::Online => "ONLINE",
                        lab::LabStatus::Degraded => "DEGRADED",
                        lab::LabStatus::Offline => "OFFLINE",
                        lab::LabStatus::Stale => "STALE",
                        lab::LabStatus::Malformed => "INVALID",
                        lab::LabStatus::Pending => "CHECKING",
                        lab::LabStatus::Unconfigured => "INTERNAL ONLY",
                    }
                }
            },
        );
        let live_detail = result.map_or_else(
            || {
                if internal {
                    "Internal-only · no remote probe".to_string()
                } else if is_checking {
                    "Waiting for endpoint response".to_string()
                } else {
                    "Refresh to check this endpoint".to_string()
                }
            },
            |result| result.detail.clone(),
        );
        let latency = result
            .and_then(|result| result.latency_ms)
            .map_or_else(|| "—".to_string(), |millis| format!("{millis} ms"));
        Some(LabServiceCardData {
            id: service.id.clone().into(),
            name: service.name.clone().into(),
            category: service.category.clone().into(),
            description: service.description.clone().into(),
            ports: service.ports.clone().into(),
            live_state: live_state.into(),
            live_detail: live_detail.into(),
            inventory_state: if service.inventory_status.trim().is_empty() {
                "No Docker state recorded".into()
            } else {
                service.inventory_status.clone().into()
            },
            probe_kind: service.kind.label().into(),
            latency: latency.into(),
            checked_at: lab_checked_at_label(result, internal).into(),
            url: service.url.clone().into(),
            is_internal: internal,
        })
    }).collect::<Vec<_>>();
    ui.set_lab_visible_service_count(cards.len() as i32);
    ui.set_lab_visible_count_text(
        format!("Showing {} of {} services", cards.len(), config.services.len()).into(),
    );
    ui.set_lab_service_cards(slint::ModelRc::new(slint::VecModel::from_iter(cards)));
}

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
const MAX_AI_CONTEXT_BYTES: usize = 16 * 1024;

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
fn bounded_ai_context(source: &str, captured_at: &str, body: String) -> String {
    const TRUNCATION_NOTICE: &str = "\n[Context truncated to 16 KiB]";
    let mut text = format!(
        "Source: {source}\nCaptured: {captured_at}\n\n{body}"
    );
    if text.len() <= MAX_AI_CONTEXT_BYTES {
        return text;
    }
    let limit = MAX_AI_CONTEXT_BYTES.saturating_sub(TRUNCATION_NOTICE.len());
    let mut boundary = limit.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text.truncate(boundary);
    text.push_str(TRUNCATION_NOTICE);
    text
}

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
fn append_ai_context_line(body: &mut String, label: &str, value: impl std::fmt::Display) {
    body.push_str(label);
    body.push_str(": ");
    body.push_str(&value.to_string());
    body.push('\n');
}

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
fn ai_context_capture_time(ui: &AppWindow) -> String {
    let date = ui.get_home_date().to_string();
    let clock = ui.get_home_clock().to_string();
    match (date.trim().is_empty(), clock.trim().is_empty()) {
        (true, true) => "current dashboard state".to_string(),
        (true, false) => clock,
        (false, true) => date,
        (false, false) => format!("{date} {clock}"),
    }
}

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
fn build_ai_context_attachment(
    ui: &AppWindow,
    kind: &str,
    lab_config_state: &Rc<RefCell<lab::LabConfig>>,
    lab_snapshot_state: &Rc<RefCell<Option<lab::LabSnapshot>>>,
    weather_state: &Rc<RefCell<WeatherUiState>>,
    notes_store: &Rc<RefCell<notes::NotesStore>>,
    notes_selection: &Rc<RefCell<Option<usize>>>,
    clipboard_history: &Rc<RefCell<clipboard::ClipboardHistory>>,
    clipboard_selection: &Rc<RefCell<Option<usize>>>,
) -> Result<darkboard_poc::ai_attachments::Attachment, String> {
    let captured_at = ai_context_capture_time(ui);
    let (source, body) = match kind {
        "hardware" => {
            let mut body =
                "These are the current dashboard values already visible in Darkboard. "
                    .to_string();
            body.push('\n');
            append_ai_context_line(&mut body, "Telemetry", ui.get_telemetry_status_text());
            append_ai_context_line(&mut body, "Thermal feeds", ui.get_thermal_status_text());
            append_ai_context_line(
                &mut body,
                ui.get_cpu_heading_text().as_str(),
                format!(
                    "{} · {} · {}",
                    ui.get_cpu_value(),
                    ui.get_cpu_detail_text(),
                    ui.get_cpu_temperature_text()
                ),
            );
            append_ai_context_line(
                &mut body,
                ui.get_gpu_heading_text().as_str(),
                format!(
                    "{} · {} · {}",
                    ui.get_gpu_value(),
                    ui.get_gpu_detail_text(),
                    ui.get_gpu_temperature_text()
                ),
            );
            append_ai_context_line(
                &mut body,
                "Memory",
                format!("{} · {}", ui.get_memory_value(), ui.get_memory_detail_text()),
            );
            append_ai_context_line(
                &mut body,
                "Disk",
                format!("{} · {}", ui.get_disk_value(), ui.get_disk_detail_text()),
            );
            let alert = ui.get_system_alert_attention_text();
            if !alert.trim().is_empty() {
                append_ai_context_line(&mut body, "Alert", alert);
            }
            ("hardware", body)
        }
        kind if kind.strip_prefix("home-lab-service:").is_some() => {
            let service_id = kind.strip_prefix("home-lab-service:").unwrap_or_default().trim();
            if service_id.is_empty() {
                return Err("Home Lab service context is missing a service ID".to_string());
            }
            let config = lab_config_state.borrow();
            let service = config
                .services
                .iter()
                .find(|service| service.id == service_id)
                .ok_or_else(|| "The selected Home Lab service is no longer configured".to_string())?;
            let snapshot = lab_snapshot_state
                .borrow()
                .clone()
                .ok_or_else(|| "Home Lab context is unavailable; refresh the panel first".to_string())?;
            let result = snapshot
                .services
                .iter()
                .find(|result| result.service.id == service.id);
            let internal = service.kind == lab::ProbeKind::Manual;
            let status = result.map_or_else(
                || {
                    if internal {
                        "internal-only".to_string()
                    } else if snapshot.status == lab::LabStatus::Pending {
                        "checking".to_string()
                    } else {
                        "not checked".to_string()
                    }
                },
                |result| result.status.label().to_string(),
            );
            let detail = result.map_or_else(
                || {
                    if internal {
                        "Internal-only · no remote probe".to_string()
                    } else {
                        "No cached result".to_string()
                    }
                },
                |result| {
                    let latency = result
                        .latency_ms
                        .map_or_else(|| "—".to_string(), |value| format!("{value} ms"));
                    format!("{} · {latency}", result.detail)
                },
            );
            let mut body = String::new();
            append_ai_context_line(&mut body, "Name", &service.name);
            append_ai_context_line(&mut body, "Category", &service.category);
            append_ai_context_line(&mut body, "Probe", service.kind.label());
            append_ai_context_line(&mut body, "Description", &service.description);
            append_ai_context_line(&mut body, "Ports", &service.ports);
            append_ai_context_line(&mut body, "Status", status);
            append_ai_context_line(&mut body, "Detail", detail);
            append_ai_context_line(
                &mut body,
                "Checked",
                lab_checked_at_label(result, internal),
            );
            append_ai_context_line(
                &mut body,
                "Inventory",
                if service.inventory_status.trim().is_empty() {
                    "No Docker state recorded"
                } else {
                    service.inventory_status.as_str()
                },
            );
            ("home-lab-service", body)
        }
        "home-lab" => {
            let config = lab_config_state.borrow();
            let snapshot = lab_snapshot_state
                .borrow()
                .clone()
                .ok_or_else(|| "Home Lab context is unavailable; refresh the panel first".to_string())?;
            let mut body = String::new();
            append_ai_context_line(&mut body, "Title", &config.title);
            append_ai_context_line(&mut body, "Status", snapshot.status.label());
            append_ai_context_line(&mut body, "Summary", &snapshot.summary);
            append_ai_context_line(&mut body, "Checked", &snapshot.checked_at);
            let alert = ui.get_home_lab_attention_text();
            if !alert.trim().is_empty() {
                append_ai_context_line(&mut body, "Alert", alert);
            }
            body.push_str("Services:\n");
            if config.services.is_empty() {
                body.push_str("- none configured\n");
            } else {
                for service in &config.services {
                    let result = snapshot
                        .services
                        .iter()
                        .find(|result| result.service.id == service.id);
                    let status = result.map_or_else(
                        || {
                            if service.kind == lab::ProbeKind::Manual {
                                "internal-only".to_string()
                            } else {
                                "not checked".to_string()
                            }
                        },
                        |result| result.status.label().to_string(),
                    );
                    let detail = result.map_or_else(
                        || "no cached result".to_string(),
                        |result| {
                            let latency = result
                                .latency_ms
                                .map_or_else(|| "—".to_string(), |value| format!("{value} ms"));
                            format!("{} · {latency}", result.detail)
                        },
                    );
                    body.push_str(&format!(
                        "- {} · {} · {} · {}\n",
                        service.name,
                        service.kind.label(),
                        status,
                        detail
                    ));
                }
            }
            ("home-lab", body)
        }
        "performance" => {
            let mut body = String::from(
                "These are the current Performance values visible in Darkboard.\n",
            );
            append_ai_context_line(&mut body, "Telemetry", ui.get_telemetry_status_text());
            append_ai_context_line(&mut body, "Thermal feeds", ui.get_thermal_status_text());
            append_ai_context_line(
                &mut body,
                ui.get_cpu_heading_text().as_str(),
                format!(
                    "{} · {} · {}",
                    ui.get_cpu_value(),
                    ui.get_cpu_detail_text(),
                    ui.get_cpu_temperature_text()
                ),
            );
            append_ai_context_line(
                &mut body,
                ui.get_gpu_heading_text().as_str(),
                format!(
                    "{} · {} · {}",
                    ui.get_gpu_value(),
                    ui.get_gpu_detail_text(),
                    ui.get_gpu_temperature_text()
                ),
            );
            append_ai_context_line(
                &mut body,
                "Memory",
                format!("{} · {}", ui.get_memory_value(), ui.get_memory_detail_text()),
            );
            append_ai_context_line(
                &mut body,
                "Disk",
                format!("{} · {}", ui.get_disk_value(), ui.get_disk_detail_text()),
            );
            body.push_str("Top CPU processes:\n");
            let cpu_names = ui.get_process_cpu_names();
            let cpu_values = ui.get_process_cpu_values();
            for index in 0..cpu_names.row_count().min(cpu_values.row_count()) {
                if let (Some(name), Some(value)) = (cpu_names.row_data(index), cpu_values.row_data(index))
                    && name.trim() != "—"
                {
                    body.push_str(&format!("- {} · {}\n", name, value));
                }
            }
            body.push_str("Top memory processes:\n");
            let memory_names = ui.get_process_memory_names();
            let memory_values = ui.get_process_memory_values();
            for index in 0..memory_names.row_count().min(memory_values.row_count()) {
                if let (Some(name), Some(value)) = (memory_names.row_data(index), memory_values.row_data(index))
                    && name.trim() != "—"
                {
                    body.push_str(&format!("- {} · {}\n", name, value));
                }
            }
            body.push_str("Drive rows:\n");
            let drive_rows = ui.get_drive_rows();
            for index in 0..drive_rows.row_count() {
                if let Some(row) = drive_rows.row_data(index) {
                    body.push_str(&format!("- {row}\n"));
                }
            }
            ("performance", body)
        }
        "media" => {
            if ui.get_media_session_id_text().trim().is_empty() {
                return Err("Media context is unavailable; no current session is selected".to_string());
            }
            let mut body = String::new();
            append_ai_context_line(&mut body, "Title", ui.get_media_title_text());
            append_ai_context_line(&mut body, "Artist", ui.get_media_artist_text());
            append_ai_context_line(&mut body, "Album", ui.get_media_album_text());
            append_ai_context_line(&mut body, "Source", ui.get_media_source_text());
            append_ai_context_line(&mut body, "Status", ui.get_media_status_text());
            append_ai_context_line(&mut body, "Position", ui.get_media_position_text());
            ("media", body)
        }
        "weather" => {
            let weather = weather_state.borrow();
            if !weather.snapshot.context_available() {
                return Err("Weather context is unavailable; configure a location first".to_string());
            }
            let snapshot = &weather.snapshot;
            let mut body = String::new();
            append_ai_context_line(&mut body, "Status", snapshot.status_label());
            append_ai_context_line(&mut body, "Location", &snapshot.location);
            append_ai_context_line(&mut body, "Condition", &snapshot.condition);
            append_ai_context_line(
                &mut body,
                "Temperature",
                snapshot.temperature_label(snapshot.units),
            );
            append_ai_context_line(
                &mut body,
                "Feels like",
                snapshot.feels_like_label(snapshot.units),
            );
            append_ai_context_line(&mut body, "Humidity", snapshot.humidity_label());
            append_ai_context_line(&mut body, "Wind", snapshot.wind_label(snapshot.units));
            append_ai_context_line(&mut body, "Range", snapshot.range_label(snapshot.units));
            append_ai_context_line(&mut body, "Rain", snapshot.peak_rain_value_label());
            append_ai_context_line(&mut body, "UV", snapshot.uv_label());
            append_ai_context_line(&mut body, "Observed", &snapshot.observed_at);
            append_ai_context_line(
                &mut body,
                "Age",
                snapshot
                    .age_minutes
                    .map_or_else(|| "unknown".to_string(), |age| format!("{age} min")),
            );
            ("weather", body)
        }
        "note" => {
            let selected = *notes_selection.borrow();
            let store = notes_store.borrow();
            let note = selected
                .and_then(|index| store.notes().get(index))
                .ok_or_else(|| "Select a note before attaching note context".to_string())?;
            let mut body = String::new();
            append_ai_context_line(&mut body, "Title", notes::display_title(note));
            append_ai_context_line(&mut body, "Modified", note.modified_unix_ms);
            body.push_str("Body:\n");
            body.push_str(&note.body);
            ("selected note", body)
        }
        "clipboard" => {
            let history = clipboard_history.borrow();
            let selected = (*clipboard_selection.borrow())
                .ok_or_else(|| "Select a clipboard item before attaching clipboard context".to_string())?;
            let entry = history
                .entries()
                .get(selected)
                .ok_or_else(|| "The selected clipboard item is no longer available".to_string())?;
            let mut body = String::new();
            append_ai_context_line(&mut body, "Selection", "selected");
            append_ai_context_line(
                &mut body,
                "Captured",
                clipboard::captured_at_label(entry.captured_unix_ms),
            );
            body.push_str("Text:\n");
            body.push_str(&entry.text);
            ("selected clipboard", body)
        }
        _ => return Err("Unknown AI context source".to_string()),
    };
    let text = bounded_ai_context(source, &captured_at, body);
    Ok(darkboard_poc::ai_attachments::Attachment::context_text(
        format!("context: {source}"),
        text,
    ))
}

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
fn attach_ai_context(
    ui: &AppWindow,
    kind: &str,
    attachment_store: &Arc<Mutex<Vec<darkboard_poc::ai_attachments::Attachment>>>,
    lab_config_state: &Rc<RefCell<lab::LabConfig>>,
    lab_snapshot_state: &Rc<RefCell<Option<lab::LabSnapshot>>>,
    weather_state: &Rc<RefCell<WeatherUiState>>,
    notes_store: &Rc<RefCell<notes::NotesStore>>,
    notes_selection: &Rc<RefCell<Option<usize>>>,
    clipboard_history: &Rc<RefCell<clipboard::ClipboardHistory>>,
    clipboard_selection: &Rc<RefCell<Option<usize>>>,
) -> Result<(String, String), String> {
    let incoming = build_ai_context_attachment(
        ui,
        kind,
        lab_config_state,
        lab_snapshot_state,
        weather_state,
        notes_store,
        notes_selection,
        clipboard_history,
        clipboard_selection,
    )?;
    let mut current = attachment_store
        .lock()
        .map_err(|_| "AI attachment storage is unavailable".to_string())?;
    darkboard_poc::ai_attachments::replace_context(&mut current, incoming)?;
    Ok((
        darkboard_poc::ai_attachments::summary(&current),
        darkboard_poc::ai_attachments::context_preview(&current),
    ))
}

fn apply_utility_rows(
    ui: &AppWindow,
    query: &str,
    launcher_shortcuts: &utilities::LauncherShortcuts,
    lab_config: &lab::LabConfig,
    notes_store: &notes::NotesStore,
) {
    fn models(
        items: &[utilities::UtilityItem],
    ) -> (
        slint::ModelRc<slint::SharedString>,
        slint::ModelRc<slint::SharedString>,
        slint::ModelRc<slint::SharedString>,
        slint::ModelRc<slint::SharedString>,
    ) {
        (
            weather_string_model(items.iter().map(utilities::row).collect()),
            weather_string_model(
                items
                    .iter()
                    .map(|item| utilities::icon_path(item.id).to_string())
                    .collect(),
            ),
            weather_string_model(items.iter().map(|item| item.title.to_string()).collect()),
            weather_string_model(
                items
                    .iter()
                    .map(|item| item.description.to_string())
                    .collect(),
            ),
        )
    }

    let settings = utilities::filtered_items(query, "Windows settings");
    let tools = utilities::filtered_items(query, "Everyday tools");
    let places = utilities::filtered_items(query, "Places & workspace");
    let custom = launcher_shortcuts.filtered(query);
    let lab_services = if query.trim().is_empty() {
        Vec::new()
    } else {
        utilities::filtered_lab_services(&lab_config.services, query)
    };
    let notes = utilities::filtered_notes(notes_store.notes(), query);
    let (actions, icons, titles, details) = models(&settings);
    ui.set_utility_settings_actions(actions);
    ui.set_utility_settings_icons(icons);
    ui.set_utility_settings_titles(titles);
    ui.set_utility_settings_details(details);
    let (actions, icons, titles, details) = models(&tools);
    ui.set_utility_tool_actions(actions);
    ui.set_utility_tool_icons(icons);
    ui.set_utility_tool_titles(titles);
    ui.set_utility_tool_details(details);
    let (actions, icons, titles, details) = models(&places);
    ui.set_utility_place_actions(actions);
    ui.set_utility_place_icons(icons);
    ui.set_utility_place_titles(titles);
    ui.set_utility_place_details(details);
    ui.set_utility_custom_actions(weather_string_model(
        custom.iter().map(|shortcut| utilities::custom_row(shortcut)).collect(),
    ));
    ui.set_utility_custom_icons(weather_string_model(
        custom
            .iter()
            .map(|_| utilities::custom_icon_path().to_string())
            .collect(),
    ));
    ui.set_utility_custom_titles(weather_string_model(
        custom.iter().map(|shortcut| shortcut.title.clone()).collect(),
    ));
    ui.set_utility_custom_details(weather_string_model(
        custom
            .iter()
            .map(|shortcut| format!("{} · {}", shortcut.kind.label(), shortcut.target))
            .collect(),
    ));
    ui.set_utility_custom_favorites(slint::ModelRc::new(slint::VecModel::from_iter(
        custom.iter().map(|shortcut| shortcut.favorite),
    )));
    ui.set_utility_lab_actions(weather_string_model(
        lab_services
            .iter()
            .map(|service| utilities::lab_service_row(service))
            .collect(),
    ));
    ui.set_utility_lab_icons(weather_string_model(
        lab_services
            .iter()
            .map(|_| utilities::lab_icon_path().to_string())
            .collect(),
    ));
    ui.set_utility_lab_titles(weather_string_model(
        lab_services
            .iter()
            .map(|service| service.name.clone())
            .collect(),
    ));
    ui.set_utility_lab_details(weather_string_model(
        lab_services
            .iter()
            .map(|service| {
                let destination = if service.url.trim().is_empty() {
                    "Internal-only service".to_string()
                } else {
                    service.url.clone()
                };
                format!("Home Lab · {} · {destination}", service.kind.label())
            })
            .collect(),
    ));
    ui.set_utility_note_actions(weather_string_model(
        notes
            .iter()
            .map(|(index, note)| utilities::note_row(*index, note))
            .collect(),
    ));
    ui.set_utility_note_icons(weather_string_model(
        notes
            .iter()
            .map(|_| utilities::note_icon_path().to_string())
            .collect(),
    ));
    ui.set_utility_note_titles(weather_string_model(
        notes
            .iter()
            .map(|(_, note)| notes::display_title(note).to_string())
            .collect(),
    ));
    ui.set_utility_note_details(weather_string_model(
        notes
            .iter()
            .map(|(_, note)| {
                if note.pinned {
                    "Notes · pinned".to_string()
                } else {
                    "Notes · local".to_string()
                }
            })
            .collect(),
    ));

    let count = settings.len()
        + tools.len()
        + places.len()
        + custom.len()
        + lab_services.len()
        + notes.len();
    let filter_active = !query.trim().is_empty();
    ui.set_utility_filter_active(filter_active);
    let feedback = if !filter_active {
        format!(
            "{count} shortcuts · {} custom · local Windows actions",
            launcher_shortcuts.shortcuts.len()
        )
    } else {
        format!("{count} matching result(s)")
    };
    ui.set_utility_feedback(feedback.into());
}

fn refresh_utility_rows_if_searching(
    ui: &AppWindow,
    launcher_shortcuts: &Rc<RefCell<utilities::LauncherShortcuts>>,
    lab_config: &Rc<RefCell<lab::LabConfig>>,
    notes_store: &Rc<RefCell<notes::NotesStore>>,
) {
    if ui.get_selected_tab() != "Utilities" {
        return;
    }
    let query = ui.get_utility_search().to_string();
    if query.trim().is_empty() {
        return;
    }
    apply_utility_rows(
        ui,
        &query,
        &launcher_shortcuts.borrow(),
        &lab_config.borrow(),
        &notes_store.borrow(),
    );
}

fn save_launcher_shortcuts_async(
    ui: &AppWindow,
    shortcuts: &utilities::LauncherShortcuts,
    path: &std::path::Path,
    save_lock: &Arc<Mutex<()>>,
    save_generation: &Arc<AtomicU64>,
) {
    let snapshot = shortcuts.clone();
    let path = path.to_path_buf();
    let save_lock = Arc::clone(save_lock);
    let save_generation = Arc::clone(save_generation);
    let generation = save_generation.fetch_add(1, Ordering::AcqRel) + 1;
    let weak = ui.as_weak();
    thread::spawn(move || {
        let result: Result<Option<()>, String> = save_lock
            .lock()
            .map_err(|_| "Launcher shortcut storage is unavailable".to_string())
            .and_then(|_| {
                if save_generation.load(Ordering::Acquire) != generation {
                    return Ok(None);
                }
                snapshot
                    .save(&path)
                    .map(|_| Some(()))
                    .map_err(|error| format!("Could not save launcher shortcuts: {error}"))
            });
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                if save_generation.load(Ordering::Acquire) != generation {
                    return;
                }
                let feedback = match result {
                    Ok(Some(())) => "Launcher shortcuts saved".to_string(),
                    Ok(None) => return,
                    Err(error) => error,
                };
                ui.set_utility_feedback(feedback.into());
            }
        });
    });
}

fn settings_snapshot(
    state: &state::DemoState,
    media_selection: &media::MediaSelection,
    window_geometry: Option<settings::WindowGeometry>,
) -> settings::AppSettings {
    settings::AppSettings::for_runtime_with_media(
        &state.selected_tab,
        state.larger_text,
        &media_selection.storage_key(),
    )
    .with_light_theme(state.light_theme)
    .with_accent_theme(&state.accent_theme)
    .with_remember_last_tab(state.remember_last_tab)
    .with_temperature_limits(state.cpu_temp_limit_c, state.gpu_temp_limit_c)
    .with_search_preferences(&state.search_browser, &state.search_url)
    .with_window_geometry(window_geometry)
}

#[cfg(feature = "hook-live")]
fn keyboard_shortcut_draft(
    text: &str,
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
) -> Option<String> {
    use slint::platform::Key;

    if meta || !(control || alt) {
        return None;
    }

    let mut chars = text.chars();
    let key = chars.next()?;
    if chars.next().is_some() {
        return None;
    }

    let key = if key.is_ascii_alphanumeric() {
        key.to_ascii_uppercase().to_string()
    } else if let Some(index) = [
        Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6,
        Key::F7, Key::F8, Key::F9, Key::F10, Key::F11,
    ]
    .iter()
    .position(|function_key| key == char::from(*function_key))
    {
        format!("F{}", index + 1)
    } else if shift {
        // Slint exposes translated text, including these shifted top-row digits.
        ")!@#$%^&*(".find(key)?.to_string()
    } else {
        return None;
    };

    let control = if control { "Ctrl+" } else { "" };
    let alt = if alt { "Alt+" } else { "" };
    let shift = if shift { "Shift+" } else { "" };
    Some(format!("{control}{alt}{shift}{key}"))
}

#[cfg(feature = "hook-live")]
fn capture_keyboard_shortcut(
    ui: &AppWindow,
    text: &str,
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
) {
    if let Some(draft) = keyboard_shortcut_draft(text, control, alt, shift, meta) {
        ui.set_keyboard_shortcut_draft(draft.into());
        ui.set_keyboard_shortcut_status("Press Apply to save this shortcut.".into());
    } else {
        ui.set_keyboard_shortcut_status(
            "Use Ctrl or Alt with A–Z, 0–9, or F1–F11. Add Shift if needed.".into(),
        );
    }
}

#[cfg(all(test, feature = "hook-live"))]
mod shortcut_capture_tests {
    use super::keyboard_shortcut_draft;
    use slint::platform::Key;

    #[test]
    fn records_letters_shifted_digits_and_function_keys() {
        for (text, ctrl, alt, shift, expected) in [
            ("d".to_string(), true, false, true, "Ctrl+Shift+D"),

            ("@".to_string(), true, false, true, "Ctrl+Shift+2"),
            (char::from(Key::F11).to_string(), false, true, false, "Alt+F11"),
        ] {
            assert_eq!(
                keyboard_shortcut_draft(&text, ctrl, alt, shift, false).as_deref(),
                Some(expected),
            );
        }
    }

    #[test]
    fn rejects_unsupported_keys_and_modifiers() {
        let f12 = char::from(Key::F12).to_string();
        for (text, ctrl, alt, shift, meta) in [
            ("", true, false, false, false),
            ("dd", true, false, false, false),
            ("\u{4}", true, false, false, false),
            ("\u{a}", true, false, false, false),
            ("D", false, false, true, false),
            ("D", true, false, false, true),
            ("@", false, true, false, false),
            (f12.as_str(), false, true, false, false),
        ] {
            assert_eq!(keyboard_shortcut_draft(text, ctrl, alt, shift, meta), None);
        }
    }
}

#[cfg(feature = "hook-live")]
fn change_keyboard_shortcut(
    ui: &AppWindow,
    owner: &darkboard_poc::hooks::GlobalShortcutOwner,
    input: Option<&str>,
) {
    if ui.get_keyboard_shortcut_busy() {
        return;
    }
    ui.set_keyboard_shortcut_busy(true);
    ui.set_keyboard_shortcut_status("".into());
    let weak = ui.as_weak();
    if let Err(error) = owner.change_keyboard_hotkey(input, move |result| {
        let _ = weak.upgrade_in_event_loop(move |ui| apply_keyboard_shortcut_result(&ui, result));
    }) {
        apply_keyboard_shortcut_result(ui, Err(error));
    }
}

#[cfg(feature = "hook-live")]
fn apply_keyboard_shortcut_result(ui: &AppWindow, result: Result<Option<String>, String>) {
    ui.set_keyboard_shortcut_busy(false);
    match result {
        Ok(active) => {
            let active: slint::SharedString = active.unwrap_or_default().into();
            ui.set_keyboard_shortcut_current(active.clone());
            ui.set_keyboard_shortcut_draft(active);
            ui.set_keyboard_shortcut_status("".into());
        }
        Err(error) => {
            let current = ui.get_keyboard_shortcut_current();
            let message = if current.is_empty() {
                error
            } else {
                format!("{error} Active: {current}.")
            };
            ui.set_keyboard_shortcut_status(message.into());
        }
    }
}

fn settings_import_summary(settings: &settings::AppSettings) -> String {
    let theme = if settings.light_theme { "Light" } else { "Dark" };
    let accent = match settings.accent_theme.as_str() {
        "violet" => "Violet",
        "blue" => "Blue",
        "rog" => "ROG",
        _ => "Cyan",
    };
    let text_size = if settings.larger_text { "Larger text" } else { "Standard text" };
    let browser = match settings.search_browser.as_str() {
        "firefox" => "Firefox",
        "internet-explorer" => "Internet Explorer",
        "chrome" => "Chrome",
        _ => "Brave",
    };
    let search_url = settings.search_url.chars().take(80).collect::<String>();
    format!(
        "{} · {} theme · {} accent · {} · CPU {:.0}°C / GPU {:.0}°C · Search: {} · {}",
        settings.selected_tab,
        theme,
        accent,
        text_size,
        settings.cpu_temp_limit_c,
        settings.gpu_temp_limit_c,
        browser,
        search_url,
    )
}

fn current_window_geometry(ui: &AppWindow) -> Option<settings::WindowGeometry> {
    let position = ui.window().position();
    let size = ui.window().size();
    let dpi = (ui.window().scale_factor() * 96.0).round() as u32;
    settings::WindowGeometry::new(position.x, position.y, size.width, size.height, dpi).sanitized()
}

fn restore_window_geometry(ui: &AppWindow, saved: Option<settings::WindowGeometry>) {
    let Some(saved) = saved.and_then(settings::WindowGeometry::sanitized) else {
        return;
    };
    let current_dpi = (ui.window().scale_factor() * 96.0).round() as u32;
    let current_dpi = current_dpi.max(1);
    let rect = darkboard_poc::geometry::scale_for_dpi(
        darkboard_poc::geometry::Rect::new(saved.x, saved.y, saved.width, saved.height),
        saved.dpi.max(1),
        current_dpi,
    );
    ui.window()
        .set_position(PhysicalPosition::new(rect.x, rect.y));
    ui.window()
        .set_size(PhysicalSize::new(rect.width, rect.height));
}

#[cfg(all(feature = "process-live", windows))]
fn process_rankings_status(snapshot: Option<&state::RuntimeProcessSnapshot>, cached_age: Option<u64>) -> String {
    let Some(snapshot) = snapshot else { return "Waiting for process sample".to_string(); };
    let condition = match snapshot.status {
        state::SnapshotStatus::Fresh => "fresh",
        state::SnapshotStatus::Stale => "stale",
        state::SnapshotStatus::Unavailable => "unavailable",
        state::SnapshotStatus::Malformed => "invalid",
    };
    let mut status = match cached_age {
        Some(age) => format!("{} processes · cached · {age}s old", snapshot.rows.len()),
        None => format!("{} processes · {condition}", snapshot.rows.len()),
    };
    if snapshot.inaccessible_count > 0 {
        status.push_str(&format!(" · {} inaccessible", snapshot.inaccessible_count));
    }
    if snapshot.truncated {
        status.push_str(" · list capped");
    }
    status
}

#[cfg(all(feature = "process-live", windows))]
fn apply_process_rankings(ui: &AppWindow, snapshot: Option<&state::RuntimeProcessSnapshot>) {
    fn memory_value(bytes: Option<u64>) -> String {
        bytes.map_or_else(
            || "—".to_string(),
            |bytes| {
                if bytes >= 1024 * 1024 * 1024 {
                    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
                } else {
                    format!("{:.0} MiB", bytes as f64 / (1024.0 * 1024.0))
                }
            },
        )
    }
    let (mut cpu_names, mut cpu_values, mut memory_names, mut memory_values) = snapshot
        .map_or_else(
            || {
                (
                    vec!["Waiting for process sample".to_string()],
                    vec!["—".to_string()],
                    vec!["Waiting for process sample".to_string()],
                    vec!["—".to_string()],
                )
            },
            |snapshot| {
                let (cpu_names, cpu_values) = snapshot
                    .rows
                    .iter()
                    .filter_map(|row| match row.cpu {
                        state::RuntimeMetric::Value(value) if value.is_finite() => {
                            Some((format!("{} · PID {}", row.name, row.pid), format!("{value:.1}%")))
                        }
                        _ => None,
                    })
                    .take(3)
                    .unzip();
                let (memory_names, memory_values) = snapshot.memory_rows.iter().map(|row| {
                    (format!("{} · PID {}", row.name, row.pid), memory_value(row.working_set_bytes))
                }).unzip();
                (cpu_names, cpu_values, memory_names, memory_values)
            },
        );
    while cpu_names.len() < 3 {
        cpu_names.push("—".to_string());
        cpu_values.push("—".to_string());
    }
    while memory_names.len() < 3 {
        memory_names.push("—".to_string());
        memory_values.push("—".to_string());
    }
    ui.set_process_cpu_names(weather_string_model(cpu_names));
    ui.set_process_cpu_values(weather_string_model(cpu_values));
    ui.set_process_memory_names(weather_string_model(memory_names));
    ui.set_process_memory_values(weather_string_model(memory_values));
}

#[cfg(all(feature = "io-live", windows))]
fn apply_io_rows(ui: &AppWindow, rows: Vec<String>) {
    let model = slint::VecModel::from_iter(rows.into_iter().map(slint::SharedString::from));
    ui.set_io_rows(slint::ModelRc::new(model));
}

#[cfg(all(feature = "telemetry-live", feature = "gpu-adapters-live", windows))]
fn apply_gpu_adapter_rows(ui: &AppWindow, rows: Vec<String>) {
    let model = slint::VecModel::from_iter(rows.into_iter().map(slint::SharedString::from));
    ui.set_gpu_adapter_rows(slint::ModelRc::new(model));
}

fn main() -> Result<(), slint::PlatformError> {
    // First: every later diagnostic, including settings and provider failures, lands in the log.
    app_log::init();
    info!(
        "Darkboard starting · version={} · features={}",
        env!("CARGO_PKG_VERSION"),
        active_features()
    );
    // Debug affordance: DARKBOARD_PANIC=1 verifies the panic hook reaches the daily log.
    if std::env::var("DARKBOARD_PANIC").is_ok() {
        panic!("startup panic requested by DARKBOARD_PANIC");
    }

    #[cfg(feature = "shell-live")]
    let start_hidden = std::env::args_os().any(|arg| arg == darkboard_poc::autostart::START_HIDDEN_ARG);

    #[cfg(feature = "shell-live")]
    let mut shell_owner =
        match darkboard_poc::shell::acquire().map_err(slint::PlatformError::Other)? {
            darkboard_poc::shell::Startup::Owner(owner) => owner,
            darkboard_poc::shell::Startup::Existing => {
                if !start_hidden {
                    darkboard_poc::shell::activate_existing().map_err(slint::PlatformError::Other)?;
                }
                return Ok(());
            }
        };

    let loaded_settings = settings::load();
    let youtube_preferences_path = youtube::preferences_path(&settings::settings_path());
    let youtube_preferences_state = {
        let mut preferences = match std::fs::read(&youtube_preferences_path) {
            Ok(contents) => match serde_json::from_slice::<youtube::YoutubePreferences>(&contents) {
                Ok(preferences) => preferences,
                Err(error) => {
                    warn!("could not read YouTube download preferences: {error}");
                    youtube::YoutubePreferences::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                youtube::YoutubePreferences::default()
            }
            Err(error) => {
                warn!("could not load YouTube download preferences: {error}");
                youtube::YoutubePreferences::default()
            }
        };
        preferences.sanitize();
        Rc::new(RefCell::new(preferences))
    };
    #[cfg(feature = "codex-live")]
    let codex_preferences_path =
        settings::settings_path().with_file_name("codex-preferences.json");
    #[cfg(feature = "codex-live")]
    let codex_preferences_state = {
        let preferences = match darkboard_poc::codex_live::Preferences::load(
            &codex_preferences_path,
        ) {
            Ok(preferences) => preferences,
            Err(error) => {
                warn!("could not load Codex model preferences: {error}");
                darkboard_poc::codex_live::Preferences::default()
            }
        };
        Rc::new(RefCell::new(preferences))
    };
    #[cfg(feature = "copilot-live")]
    let copilot_preferences_path =
        settings::settings_path().with_file_name("copilot-preferences.json");
    #[cfg(feature = "copilot-live")]
    let copilot_preferences_state = {
        let preferences = match darkboard_poc::copilot_live::Preferences::load(
            &copilot_preferences_path,
        ) {
            Ok(preferences) => preferences,
            Err(error) => {
                warn!("could not load Copilot preferences: {error}");
                darkboard_poc::copilot_live::Preferences::default()
            }
        };
        Rc::new(RefCell::new(preferences))
    };
    let saved_window_geometry = loaded_settings.settings.window_geometry;
    if let settings::LoadStatus::FutureSchema(version) = loaded_settings.status {
        warn!("settings schema {version} is newer than this build; preserving it without writes");
    }
    let settings_writer = loaded_settings
        .writable
        .then(|| Rc::new(settings::SettingsWriter::new(loaded_settings.path.clone())));
    let settings_file_path = loaded_settings.path.clone();
    let settings_transfer_available =
        loaded_settings.writable && cfg!(all(windows, feature = "home-platform"));

    let launcher_shortcuts_path = utilities::LauncherShortcuts::path();
    let (launcher_shortcuts, launcher_shortcuts_load_error) =
        match utilities::LauncherShortcuts::load(&launcher_shortcuts_path) {
            Ok(shortcuts) => (shortcuts, None),
            Err(error) => {
                warn!("could not load launcher shortcuts: {error}");
                (utilities::LauncherShortcuts::default(), Some(error))
            }
        };
    let launcher_shortcuts_state = Rc::new(RefCell::new(launcher_shortcuts));
    let launcher_shortcuts_save_lock = Arc::new(Mutex::new(()));
    let launcher_shortcuts_save_generation = Arc::new(AtomicU64::new(0));

    let ui = AppWindow::new()?;
    wiring::wire_dock_preferences(&ui);
    #[cfg(all(windows, feature = "ai-voice"))]
    let voice_runtime = {
        let path = settings_file_path.with_file_name("voice.json");
        ai_voice_preferences::wire(&ui, path.clone());
        ai_voice_ui::wire(&ui, path)
    };
    ui.set_youtube_download_busy(false);
    ui.set_youtube_download_progress(0.0);
    let youtube_download_control = Rc::new(RefCell::new(None::<YoutubeDownloadControl>));
    let youtube_download_generation = Arc::new(AtomicU64::new(0));
    {
        let preferences = youtube_preferences_state.borrow();
        ui.set_youtube_url(preferences.url.clone().into());
        ui.set_youtube_download_location(
            preferences.download_directory.to_string_lossy().into_owned().into(),
        );
        ui.set_youtube_status_text(
            if preferences.url.is_empty() {
                "Paste a YouTube URL to begin"
            } else {
                "Ready to download audio"
            }
            .into(),
        );
    }
    {
        let weak = ui.as_weak();
        let preferences_state = Rc::clone(&youtube_preferences_state);
        let preferences_path = youtube_preferences_path.clone();
        ui.on_youtube_save_location_requested(move |location| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let requested_directory = PathBuf::from(location.as_str());
            let (preferences, location_was_invalid) = {
                let mut preferences = preferences_state.borrow_mut();
                preferences.url = ui.get_youtube_url().to_string();
                preferences.download_directory = requested_directory.clone();
                preferences.sanitize();
                let location_was_invalid = preferences.download_directory != requested_directory;
                (preferences.clone(), location_was_invalid)
            };
            if location_was_invalid {
                ui.set_youtube_download_location(
                    preferences.download_directory.to_string_lossy().into_owned().into(),
                );
                ui.set_youtube_status_text("Choose an absolute download location.".into());
                return;
            }
            match settings::write_json_atomic(&preferences_path, &preferences) {
                Ok(()) => {
                    ui.set_youtube_download_location(
                        preferences.download_directory.to_string_lossy().into_owned().into(),
                    );
                    ui.set_youtube_status_text("Download location saved.".into());
                }
                Err(error) => ui.set_youtube_status_text(
                    format!("Could not save download location: {error}").into(),
                ),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let control = Rc::clone(&youtube_download_control);
        ui.on_youtube_cancel_requested(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let control = control.borrow();
            let Some(control) = control.as_ref() else {
                return;
            };
            if control.cancelled.swap(true, Ordering::AcqRel) {
                return;
            }
            info!("cancelling YouTube audio download");
            ui.set_youtube_status_text("Cancelling download…".into());
            match control.child.lock() {
                Ok(mut child) => {
                    if let Some(child) = child.as_mut()
                        && let Err(error) = child.kill()
                    {
                        warn!("could not cancel YouTube audio download: {error}");
                    }
                }
                Err(_) => warn!("could not cancel YouTube audio download: process state was poisoned"),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let preferences_state = Rc::clone(&youtube_preferences_state);
        let preferences_path = youtube_preferences_path.clone();
        let control = Rc::clone(&youtube_download_control);
        let generation = Arc::clone(&youtube_download_generation);
        ui.on_youtube_download_requested(move |url, location, format| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_youtube_download_busy() {
                return;
            }
            let requested_directory = PathBuf::from(location.as_str());
            let preferences = {
                let mut preferences = preferences_state.borrow_mut();
                preferences.url = url.to_string();
                preferences.download_directory = requested_directory.clone();
                preferences.sanitize();
                preferences.clone()
            };
            if preferences.download_directory != requested_directory {
                ui.set_youtube_download_location(
                    preferences.download_directory.to_string_lossy().into_owned().into(),
                );
                ui.set_youtube_status_text("Choose an absolute download location.".into());
                return;
            }
            let format = match youtube::YoutubeFormat::parse(format.as_str()) {
                Ok(format) => format,
                Err(error) => {
                    ui.set_youtube_status_text(format!("Cannot download: {error}").into());
                    return;
                }
            };
            let download_kind = youtube_download_kind(format);
            let arguments = match youtube::ytdlp_arguments(
                &preferences,
                Path::new("C:/Program Files/nodejs/node.exe"),
                format,
            ) {
                Ok(arguments) => arguments,
                Err(error) => {
                    ui.set_youtube_status_text(format!("Cannot download: {error}").into());
                    return;
                }
            };
            if let Err(error) = settings::write_json_atomic(&preferences_path, &preferences) {
                ui.set_youtube_status_text(
                    format!("Could not save download location: {error}").into(),
                );
                return;
            }
            ui.set_youtube_url(preferences.url.clone().into());
            ui.set_youtube_download_location(
                preferences.download_directory.to_string_lossy().into_owned().into(),
            );
            ui.set_youtube_status_text(format!("Downloading {download_kind}…").into());
            ui.set_youtube_download_progress(0.0);
            ui.set_youtube_download_busy(true);
            let request_generation = generation.fetch_add(1, Ordering::AcqRel) + 1;
            let child = Arc::new(Mutex::new(None));
            let cancelled = Arc::new(AtomicBool::new(false));
            *control.borrow_mut() = Some(YoutubeDownloadControl {
                child: Arc::clone(&child),
                cancelled: Arc::clone(&cancelled),
            });
            let weak = ui.as_weak();
            let current_generation = Arc::clone(&generation);
            let download_directory = preferences.download_directory.clone();
            let spawn = thread::Builder::new()
                .name("youtube-download".into())
                .spawn(move || {
                    let finish = |feedback: String, progress: f32| {
                        let weak = weak.clone();
                        let current_generation = Arc::clone(&current_generation);
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            if current_generation.load(Ordering::Acquire) != request_generation {
                                return;
                            }
                            ui.set_youtube_download_progress(progress);
                            ui.set_youtube_download_busy(false);
                            ui.set_youtube_status_text(feedback.into());
                        });
                    };

                    info!("starting YouTube {download_kind} download to {}", download_directory.display());
                    let mut command = ytdlp_command(&arguments);
                    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
                    let process = match command.spawn() {
                        Ok(process) => process,
                        Err(error) => {
                            warn!("could not start YouTube {download_kind} download: {error}");
                            finish(format!("Could not start yt-dlp: {error}"), 0.0);
                            return;
                        }
                    };
                    match child.lock() {
                        Ok(mut shared_child) => *shared_child = Some(process),
                        Err(_) => {
                            warn!("could not track YouTube audio download: process state was poisoned");
                            finish("Could not track the yt-dlp process.".into(), 0.0);
                            return;
                        }
                    }
                    if cancelled.load(Ordering::Acquire) {
                        if let Ok(mut shared_child) = child.lock()
                            && let Some(process) = shared_child.as_mut()
                        {
                            let _ = process.kill();
                        }
                    }

                    let pipes = match child.lock() {
                        Ok(mut shared_child) => match shared_child.as_mut() {
                            Some(process) => match (process.stdout.take(), process.stderr.take()) {
                                (Some(stdout), Some(stderr)) => Ok((stdout, stderr)),
                                _ => Err("yt-dlp did not expose both output pipes".to_string()),
                            },
                            None => Err("yt-dlp process was unavailable".to_string()),
                        },
                        Err(_) => Err("yt-dlp process state was poisoned".to_string()),
                    };
                    let (stdout, stderr) = match pipes {
                        Ok(pipes) => pipes,
                        Err(error) => {
                            warn!("could not observe YouTube {download_kind} download: {error}");
                            stop_and_reap_youtube_child(&child);
                            finish(format!("Could not observe yt-dlp output: {error}"), 0.0);
                            return;
                        }
                    };
                    let (progress_tx, progress_rx) = mpsc::channel();
                    let stdout_reader = match thread::Builder::new()
                        .name("youtube-download-stdout".into())
                        .spawn({
                            let progress_tx = progress_tx.clone();
                            move || read_youtube_stream(stdout, progress_tx)
                        }) {
                        Ok(reader) => reader,
                        Err(error) => {
                            warn!("could not start YouTube output reader: {error}");
                            stop_and_reap_youtube_child(&child);
                            finish(format!("Could not observe yt-dlp output: {error}"), 0.0);
                            return;
                        }
                    };
                    let stderr_reader = match thread::Builder::new()
                        .name("youtube-download-stderr".into())
                        .spawn(move || read_youtube_stream(stderr, progress_tx)) {
                        Ok(reader) => reader,
                        Err(error) => {
                            warn!("could not start YouTube error reader: {error}");
                            stop_and_reap_youtube_child(&child);
                            let _ = stdout_reader.join();
                            finish(format!("Could not observe yt-dlp output: {error}"), 0.0);
                            return;
                        }
                    };

                    let mut last_progress = 0.0_f32;
                    let mut last_update = Instant::now() - YOUTUBE_PROGRESS_UPDATE_INTERVAL;
                    let exit_status = loop {
                        while let Ok(progress) = progress_rx.try_recv() {
                            last_progress = last_progress.max(progress);
                            if last_update.elapsed() >= YOUTUBE_PROGRESS_UPDATE_INTERVAL || progress >= 1.0 {
                                let weak = weak.clone();
                                let current_generation = Arc::clone(&current_generation);
                                let status = format!("Downloading {download_kind}… {:.0}%", last_progress * 100.0);
                                let _ = weak.upgrade_in_event_loop(move |ui| {
                                    if current_generation.load(Ordering::Acquire) == request_generation {
                                        ui.set_youtube_download_progress(last_progress);
                                        ui.set_youtube_status_text(status.into());
                                    }
                                });
                                last_update = Instant::now();
                            }
                        }
                        let state = match child.lock() {
                            Ok(mut shared_child) => shared_child
                                .as_mut()
                                .ok_or_else(|| "yt-dlp process disappeared".to_string())
                                .and_then(|process| process.try_wait().map_err(|error| error.to_string())),
                            Err(_) => Err("yt-dlp process state was poisoned".to_string()),
                        };
                        match state {
                            Ok(Some(status)) => break Ok(status),
                            Ok(None) => thread::sleep(Duration::from_millis(25)),
                            Err(error) => break Err(error),
                        }
                    };
                    let stdout_output = stdout_reader.join().unwrap_or_else(|_| YoutubeStreamOutput {
                        error: Some("yt-dlp standard-output reader stopped unexpectedly".into()),
                        ..Default::default()
                    });
                    let stderr_output = stderr_reader.join().unwrap_or_else(|_| YoutubeStreamOutput {
                        error: Some("yt-dlp error-output reader stopped unexpectedly".into()),
                        ..Default::default()
                    });

                    if cancelled.load(Ordering::Acquire) {
                        info!("YouTube audio download cancelled");
                        finish("Download cancelled.".into(), 0.0);
                        return;
                    }
                    let status = match exit_status {
                        Ok(status) => status,
                        Err(error) => {
                            warn!("could not inspect YouTube {download_kind} download: {error}");
                            finish(format!("Could not inspect yt-dlp: {error}"), 0.0);
                            return;
                        }
                    };
                    info!("YouTube {download_kind} download exited with status {status}");
                    if !status.success() {
                        let output = if stderr_output.last_line.is_some() { &stderr_output } else { &stdout_output };
                        let feedback = youtube_failure_feedback(Some(status), output);
                        warn!("YouTube {download_kind} download failed: {feedback}");
                        finish(feedback, 0.0);
                        return;
                    }
                    if let Some(error) = stdout_output.error.or(stderr_output.error) {
                        warn!("YouTube {download_kind} download output reader failed: {error}");
                        finish(format!("Could not verify yt-dlp output: {error}"), 0.0);
                        return;
                    }
                    let output_path = stdout_output.output_path.or(stderr_output.output_path);
                    let Some(output_path) = output_path else {
                        let feedback = format!("yt-dlp completed but did not report the {download_kind} output path.");
                        warn!("YouTube {download_kind} download failed: {feedback}");
                        finish(feedback, 0.0);
                        return;
                    };
                    match verify_youtube_output_path(&output_path, &download_directory, format) {
                        Ok(path) => {
                            info!("YouTube {download_kind} download resolved output path {}", path.display());
                            finish(format!("Download complete · {}", path.display()), 1.0);
                        }
                        Err(error) => {
                            warn!("YouTube {download_kind} download failed output validation: {error}");
                            finish(format!("yt-dlp completed, but the {download_kind} output could not be verified: {error}"), 0.0);
                        }
                    }
                });
            if let Err(error) = spawn {
                warn!("could not start YouTube download worker: {error}");
                ui.set_youtube_download_busy(false);
                ui.set_youtube_download_progress(0.0);
                ui.set_youtube_status_text(format!("Could not start download: {error}").into());
            }
        });
    }
    #[cfg(all(feature = "window-platform", windows))]
    ui.set_dashboard_topmost(true);
    ui.set_thermal_status_text(thermal_status_label(None, None).into());
    restore_window_geometry(&ui, saved_window_geometry);
    let window_geometry_state = Rc::new(RefCell::new(saved_window_geometry));
    let mut state = state::DemoState {
        selected_tab: if loaded_settings.settings.remember_last_tab {
            loaded_settings.settings.selected_tab.clone()
        } else {
            settings::DEFAULT_TAB.to_string()
        },
        larger_text: loaded_settings.settings.larger_text,
        light_theme: loaded_settings.settings.light_theme,
        accent_theme: loaded_settings.settings.accent_theme.clone(),
        remember_last_tab: loaded_settings.settings.remember_last_tab,
        cpu_temp_limit_c: loaded_settings.settings.cpu_temp_limit_c,
        gpu_temp_limit_c: loaded_settings.settings.gpu_temp_limit_c,
        search_browser: loaded_settings.settings.search_browser.clone(),
        search_url: loaded_settings.settings.search_url.clone(),
        ..state::DemoState::default()
    };
    let mut events = state::EventQueue::<8>::new();
    let mut fake_provider = state::FakeTelemetryProvider::new(state.metrics, 1_000);
    let _ = fake_provider.poll(0, true, &mut events);
    while let Some(event) = events.pop_front() {
        state.apply(event);
    }
    let metric_labels = state.metric_labels();
    let metric_values = state.metrics;
    let telemetry_status = state.telemetry_status_label();
    let state = Rc::new(RefCell::new(state));
    let pending_settings_import =
        std::sync::Arc::new(std::sync::Mutex::new(None::<settings::AppSettings>));
    let attention_model = Rc::new(RefCell::new(attention::AttentionModel::default()));
    let mut activity_history = activity::ActivityHistory::new();
    if !cfg!(all(feature = "telemetry-live", windows)) {
        activity_history.record(activity::ActivitySample::from_state(&state.borrow(), 0));
    }
    apply_activity_summary(&ui, &activity_history.summary());
    #[cfg(all(any(feature = "telemetry-live", feature = "io-live"), windows))]
    let activity_started = Instant::now();
    #[cfg(all(any(feature = "telemetry-live", feature = "io-live"), windows))]
    let activity_history = Rc::new(RefCell::new(activity_history));
    #[cfg(all(feature = "window-platform", windows))]
    let _dashboard_window = watch_dashboard_window(&ui, {
        #[cfg(all(any(feature = "telemetry-live", feature = "io-live"), windows))]
        let activity_history = Rc::clone(&activity_history);
        #[cfg(all(any(feature = "telemetry-live", feature = "io-live"), windows))]
        let mut last_published = activity_history.borrow().latest();
        move |_ui| {
            #[cfg(all(any(feature = "telemetry-live", feature = "io-live"), windows))]
            if matches!(_ui.get_selected_tab().as_str(), "Dashboard" | "Performance") {
                let history = activity_history.borrow();
                let latest = history.latest();
                if latest != last_published {
                    apply_activity_summary(_ui, &history.summary());
                    last_published = latest;
                }
            }
        }
    });
    apply_drive_rows(&ui, &[]);
    apply_metric_labels(&ui, metric_labels, metric_values);
    ui.set_selected_tab(state.borrow().selected_tab.clone().into());
    ui.set_larger_text(loaded_settings.settings.larger_text);
    ui.set_light_theme(loaded_settings.settings.light_theme);
    ui.global::<ThemePalette>()
        .set_light(loaded_settings.settings.light_theme);
    ui.set_accent_theme(loaded_settings.settings.accent_theme.clone().into());
    ui.global::<ThemePalette>()
        .set_accent_theme(loaded_settings.settings.accent_theme.clone().into());
    ui.set_remember_last_tab(loaded_settings.settings.remember_last_tab);
    ui.set_cpu_temp_limit_c(loaded_settings.settings.cpu_temp_limit_c);
    ui.set_gpu_temp_limit_c(loaded_settings.settings.gpu_temp_limit_c);
    ui.set_search_browser(loaded_settings.settings.search_browser.clone().into());
    ui.set_search_url(loaded_settings.settings.search_url.clone().into());
    ui.set_search_settings_status("".into());
    ui.set_settings_transfer_available(settings_transfer_available);
    if !settings_transfer_available {
        let status = if loaded_settings.writable {
            "Settings transfer is available in the Windows desktop build."
        } else {
            "Settings are read-only because they were created by a newer build."
        };
        ui.set_settings_transfer_status(status.into());
    }
    ui.set_telemetry_status_text(telemetry_status.into());
    let home_started = Instant::now();
    let calendar_model = Rc::new(RefCell::new(home::CalendarModel::new()));
    let calendar_open = Rc::new(RefCell::new(false));
    let terminal_directory = std::env::current_dir().unwrap_or_else(|_| {
        PathBuf::from(std::path::MAIN_SEPARATOR.to_string())
    });
    ui.set_terminal_working_directory(terminal_directory.to_string_lossy().into_owned().into());
    let focus_timer = Rc::new(RefCell::new(FocusTimerState::default()));
    let focus_timer_clock = Rc::new(Timer::default());
    apply_focus_timer(&ui, &focus_timer.borrow());
    apply_calendar(&ui, &calendar_model.borrow());
    let initial_attention = {
        let current = state.borrow();
        evaluate_attention(
            &mut attention_model.borrow_mut(),
            &current,
            weather::now_ms(),
        )
    };
    apply_home_with_attention(&ui, &state.borrow(), home_started, &initial_attention);
    let weather_cache_path = weather::cache_path();
    let weather_location = weather::load_location(&weather_cache_path);
    let weather_snapshot = if weather_location.is_some() {
        weather::load_cached(
            &weather_cache_path,
            weather::now_ms(),
            weather::REFRESH_INTERVAL_MS,
        )
    } else {
        weather::WeatherSnapshot::unconfigured()
    };
    apply_weather_snapshot(&ui, &weather_snapshot);
    let media_history_path = media::MediaHistory::path();
    let media_history = Arc::new(Mutex::new(media::MediaHistory::load_or_default(
        &media_history_path,
    )));
    #[cfg(all(windows, feature = "media-live"))]
    let pending_media_history_lookup = Arc::new(Mutex::new(false));
    #[cfg(all(windows, feature = "media-live"))]
    let media_history_feedback_generation = Arc::new(AtomicU64::new(0));
    let todo_path = todo::TodoList::path();
    let loaded_todos = todo::TodoList::load(&todo_path).unwrap_or_else(|error| {
        if error.kind() != std::io::ErrorKind::NotFound {
            warn!("To do list load failed: {error}");
        }
        todo::TodoList::default()
    });
    let todo_list = Rc::new(RefCell::new(loaded_todos));
    apply_todo_state(&ui, &todo_list.borrow(), "Tasks are saved on this device");
    let reminders_path = reminders::ReminderStore::path();
    let loaded_reminders = reminders::ReminderStore::load(&reminders_path).unwrap_or_else(|error| {
        if error.kind() != std::io::ErrorKind::NotFound {
            warn!("Reminder load failed: {error}");
        }
        reminders::ReminderStore::default()
    });
    let reminder_store = Rc::new(RefCell::new(loaded_reminders));
    let notification_dispatch: Rc<RefCell<Option<Rc<dyn Fn(&str, &str)>>>> =
        Rc::new(RefCell::new(None));
    let reminder_today = home::local_day_key();
    let reminder_now = home::local_time_label();
    let (suggested_date, suggested_time) = reminders::suggested_due(&reminder_today, &reminder_now, 15);
    ui.set_reminder_date_text(suggested_date.into());
    ui.set_reminder_time_text(suggested_time.into());
    apply_reminder_state(
        &ui,
        &reminder_store.borrow(),
        &reminder_today,
        &reminder_now,
        "Set a local date and time · alerts stay active while Darkboard runs",
    );
    let _reminders_clock = {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        let notification_dispatch = Rc::clone(&notification_dispatch);
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(5), move || {
            let today = home::local_day_key();
            let now = home::local_time_label();
            let newly_due = {
                let mut store = store.borrow_mut();
                store.tick(&today, &now)
            };
            let feedback = if newly_due {
                if let Some(notify) = notification_dispatch.borrow().as_ref() {
                    notify("reminders", "A scheduled reminder is due");
                }
                save_reminder_change(
                    &store.borrow(),
                    &path,
                    "Reminder due · complete or snooze it",
                )
            } else {
                "Set a local date and time · alerts stay active while Darkboard runs".to_string()
            };
            if let Some(ui) = weak.upgrade() {
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
        timer
    };
    let water_path = water::WaterTracker::path();
    let water_today = home::local_day_key();
    let water_now = weather::now_ms();
    let mut loaded_water = match water::WaterTracker::load(&water_path, &water_today, water_now) {
        Ok(tracker) => tracker,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            water::WaterTracker::default()
        }
        Err(error) => {
            warn!("water tracker load failed: {error}");
            water::WaterTracker::default()
        }
    };
    let water_startup_changed = loaded_water.ensure_today(&water_today, water_now);
    if water_startup_changed && let Err(error) = loaded_water.save_atomic(&water_path) {
        warn!("water tracker save failed during startup: {error}");
    }
    let water_tracker = Rc::new(RefCell::new(loaded_water));
    let mut loaded_sound = SoundPreferences::load().unwrap_or_else(|error| {
        warn!("Could not load notification sound settings: {error}");
        SoundPreferences::default()
    });
    for (event, fallback) in [(SoundEvent::Reminder, reminder_store.borrow().sound_enabled()),
        (SoundEvent::WaterReminder, water_tracker.borrow().sound_enabled()), (SoundEvent::Timer, true)] {
        let enabled = loaded_sound.is_enabled_with_fallback(event, fallback);
        loaded_sound.set_enabled(event, enabled);
    }
    let sound_preferences = Rc::new(RefCell::new(loaded_sound));
    if reminder_store.borrow().sound_enabled() != sound_preferences.borrow().is_enabled(SoundEvent::Reminder) { reminder_store.borrow_mut().toggle_sound(); }
    if water_tracker.borrow().sound_enabled() != sound_preferences.borrow().is_enabled(SoundEvent::WaterReminder) { water_tracker.borrow_mut().toggle_sound(); }
    focus_timer.borrow_mut().sound_enabled = sound_preferences.borrow().is_enabled(SoundEvent::Timer);
    apply_focus_timer(&ui, &focus_timer.borrow());
    ui.set_reminder_sound_enabled(reminder_store.borrow().sound_enabled());
    publish_sound_preferences(&ui, &sound_preferences.borrow());
    let notify_user: Rc<dyn Fn(&str, &str)> = {
        let prefs = Rc::clone(&sound_preferences);
        let weak = ui.as_weak();
        Rc::new(move |id, detail| {
            if let Some(ui) = weak.upgrade() {
                match id {
                    "timer" => {
                        let visible = ui.get_timer_open();
                        ui.set_timer_attention(!visible);
                        ui.set_timer_attention_text(if visible { "" } else { detail }.into());
                    }
                    "ai-approval" | "ai-codex-completion" | "ai-codex-error" => {
                        let visible = ui.get_selected_tab() == "AI"
                            && !ui.get_ai_provider_local()
                            && !ui.get_ai_provider_copilot();
                        ui.set_ai_attention_provider("codex".into());
                        ui.set_ai_attention_text(detail.into());
                        ui.set_ai_attention(!visible);
                    }
                    "ai-copilot-completion" | "ai-copilot-error" => {
                        let visible = ui.get_selected_tab() == "AI" && ui.get_ai_provider_copilot();
                        ui.set_ai_attention_provider("copilot".into());
                        ui.set_ai_attention_text(detail.into());
                        ui.set_ai_attention(!visible);
                    }
                    "ai-local-completion" | "ai-local-error" => {
                        let visible = ui.get_selected_tab() == "AI" && ui.get_ai_provider_local();
                        ui.set_ai_attention_provider("local".into());
                        ui.set_ai_attention_text(detail.into());
                        ui.set_ai_attention(!visible);
                    }
                    "system-alerts" => {
                        let visible = ui.get_selected_tab() == "Performance";
                        ui.set_system_alert_attention(!visible);
                        ui.set_system_alert_attention_text(if visible { "" } else { detail }.into());
                    }
                    "home-lab" => {
                        let visible = ui.get_selected_tab() == "Home Lab";
                        ui.set_home_lab_attention(!visible);
                        ui.set_home_lab_attention_text(if visible { "" } else { detail }.into());
                    }
                    _ => {}
                }
            }
            let event = match id {
                "ai-local-completion" | "ai-codex-completion" | "ai-completion" | "ai-copilot-completion" => Some(SoundEvent::AiCompletion),
                "ai-local-error" | "ai-codex-error" | "ai-error" | "ai-copilot-error" => Some(SoundEvent::AiError),
                _ => SoundEvent::from_id(id),
            };
            if let Some(event) = event {
                #[cfg(feature = "shell-live")]
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_tray_notification_requested();
                }
                if prefs.borrow().should_play(event) {
                    play_focus_timer_completion_sound();
                }
            }
        })
    };
    *notification_dispatch.borrow_mut() = Some(Rc::clone(&notify_user));
    let set_sound: Rc<dyn Fn(&AppWindow, &str, bool)> = {
        let prefs = Rc::clone(&sound_preferences);
        let reminders = Rc::clone(&reminder_store);
        let water = Rc::clone(&water_tracker);
        let timer = Rc::clone(&focus_timer);
        Rc::new(move |ui, id, enabled| {
            let mut next = prefs.borrow().clone();
            if id == "master" { next.set_master_enabled(enabled); }
            else if let Some(event) = SoundEvent::from_id(id) { next.set_enabled(event, enabled); }
            else { return; }
            if let Err(error) = next.save() {
                ui.set_sound_feedback(format!("Could not save sound settings: {error}").into());
                publish_sound_preferences(ui, &prefs.borrow());
                return;
            }
            *prefs.borrow_mut() = next;
            if id == "reminders" && reminders.borrow().sound_enabled() != enabled { reminders.borrow_mut().toggle_sound(); }
            if id == "water" && water.borrow().sound_enabled() != enabled { water.borrow_mut().toggle_sound(); }
            if id == "timer" { timer.borrow_mut().sound_enabled = enabled; }
            ui.set_reminder_sound_enabled(reminders.borrow().sound_enabled());
            ui.set_water_sound_enabled(water.borrow().sound_enabled());
            ui.set_timer_sound_enabled(timer.borrow().sound_enabled);
            ui.set_sound_feedback("".into());
            publish_sound_preferences(ui, &prefs.borrow());
        })
    };
    {
        let weak = ui.as_weak();
        let set_sound = Rc::clone(&set_sound);
        ui.on_sound_setting_changed(move |id, enabled| {
            if let Some(ui) = weak.upgrade() { set_sound(&ui, id.as_str(), enabled); }
        });
    }
    let water_reminder_due = Rc::new(RefCell::new(false));
    apply_water_state(
        &ui,
        &water_tracker.borrow(),
        false,
        "Water is saved on this device",
        water_now,
    );
    let water_reminder_clock = Rc::new(Timer::default());
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        let notify_user = Rc::clone(&notify_user);
        water_reminder_clock.start(TimerMode::Repeated, Duration::from_secs(15), move || {
            let now_ms = weather::now_ms();
            let today = home::local_day_key();
            let tick = tracker.borrow_mut().tick(&today, now_ms);
            if tick.day_changed { *due.borrow_mut() = false; }
            if tick.reminder_due {
                *due.borrow_mut() = true;
                notify_user("water", "Water reminder · log a drink or snooze");
            }
            let feedback = if tick.day_changed {
                "New day · today's water log is ready"
            } else if tick.reminder_due {
                "Water reminder · log a drink or snooze it"
            } else {
                "Water is saved on this device"
            };
            if (tick.day_changed || tick.reminder_due)
                && let Err(error) = tracker.borrow().save_atomic(&path)
            {
                warn!("water reminder state save failed: {error}");
            }
            if let Some(ui) = weak.upgrade() {
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), feedback, now_ms);
            }
        });
    }
    let notes_path = notes::NotesStore::path();
    let loaded_notes = notes::NotesStore::load(&notes_path).unwrap_or_else(|error| {
        if error.kind() != std::io::ErrorKind::NotFound {
            warn!("Notes load failed: {error}");
        }
        notes::NotesStore::default()
    });
    let initial_note_selection = if loaded_notes.notes().is_empty() { None } else { Some(0) };
    let notes_store = Rc::new(RefCell::new(loaded_notes));
    let notes_selection = Rc::new(RefCell::new(initial_note_selection));
    let notes_search_state = Rc::new(RefCell::new(String::new()));
    let notes_dirty = Rc::new(RefCell::new(false));
    let notes_save_clock = Rc::new(Timer::default());
    let applied_note_selection = apply_notes_state(
        &ui,
        &notes_store.borrow(),
        initial_note_selection,
        "",
        "Notes are saved locally on this device",
    );
    *notes_selection.borrow_mut() = applied_note_selection;
    let clipboard_history = Rc::new(RefCell::new(clipboard::ClipboardHistory::default()));
    let clipboard_selection = Rc::new(RefCell::new(None::<usize>));
    let clipboard_search_state = Rc::new(RefCell::new(String::new()));
    let clipboard_capture_path = settings_file_path.with_file_name("clipboard-capture.json");
    let (initial_capture, initial_clipboard_status) =
        match clipboard::load_capture_enabled(&clipboard_capture_path) {
            Ok(enabled) => (enabled, clipboard_capture_status(enabled)),
            Err(error) => {
                warn!("could not load clipboard capture preference: {error}");
                (false, "Capture paused · could not load the saved preference")
            }
        };
    let clipboard_capture_enabled = Rc::new(RefCell::new(initial_capture));
    let calculator_completed = Rc::new(RefCell::new(false));
    let clipboard_status = Rc::new(RefCell::new(initial_clipboard_status.to_string()));
    let clipboard_baseline = Rc::new(RefCell::new(ClipboardBaseline::default()));
    apply_clipboard_state(
        &ui,
        &clipboard_history.borrow(),
        "",
        clipboard_status.borrow().as_str(),
        *clipboard_capture_enabled.borrow(),
    );
    let media_selection_state = Rc::new(RefCell::new(media::MediaSelection::parse(
        &loaded_settings.settings.media_selection,
    )));
    ui.set_media_selection_text(media_selection_state.borrow().label().into());
    #[cfg(all(feature = "media-live", windows))]
    let media_worker_slot: Rc<RefCell<Option<Rc<darkboard_poc::media_live::MediaWorker>>>> =
        Rc::new(RefCell::new(None));
    #[cfg(feature = "codex-live")]
    let codex_worker_slot: Rc<RefCell<Option<Rc<darkboard_poc::codex_live::CodexWorker>>>> =
        Rc::new(RefCell::new(None));
    #[cfg(feature = "copilot-live")]
    let copilot_worker_slot: Rc<RefCell<Option<Rc<darkboard_poc::copilot_live::CopilotWorker>>>> =
        Rc::new(RefCell::new(None));
    ui.set_codex_status_text(
        if cfg!(feature = "codex-live") {
            "Codex · optional adapter ready"
        } else {
            "Codex · provider not enabled"
        }
        .into(),
    );
    ui.set_codex_available(cfg!(feature = "codex-live"));
    ui.set_codex_connected(false);
    ui.set_codex_busy(false);
    ui.set_codex_approval_pending(false);
    ui.set_codex_approval_text("".into());
    #[cfg(feature = "codex-live")]
    {
        let preferences = codex_preferences_state.borrow();
        ui.set_codex_model_text(preferences.model.clone().into());
        ui.set_codex_reasoning_text(preferences.reasoning.clone().into());
    }
    #[cfg(not(feature = "codex-live"))]
    {
        ui.set_codex_model_text("default".into());
        ui.set_codex_reasoning_text("default".into());
    }
    ui.set_codex_workspace_text(
        std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
            .into(),
    );
    ui.set_codex_reasoning_hint_text("Connect to discover provider reasoning options".into());
    ui.set_copilot_status_text(
        if cfg!(feature = "copilot-live") {
            "Copilot · optional adapter ready"
        } else {
            "Copilot · provider not enabled"
        }
        .into(),
    );
    ui.set_copilot_available(cfg!(feature = "copilot-live"));
    ui.set_copilot_connected(false);
    ui.set_copilot_busy(false);
    #[cfg(feature = "copilot-live")]
    {
        let preferences = copilot_preferences_state.borrow();
        ui.set_copilot_model_text(preferences.model.clone().into());
        ui.set_copilot_workspace_text(preferences.workspace.clone().into());
    }
    #[cfg(not(feature = "copilot-live"))]
    {
        ui.set_copilot_model_text("default".into());
        ui.set_copilot_workspace_text(
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
                .into(),
        );
    }
    #[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
    let ai_attachment_store = std::sync::Arc::new(std::sync::Mutex::new(Vec::<darkboard_poc::ai_attachments::Attachment>::new()));
    #[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
    let _ai_attachment_callbacks = {
        let weak = ui.as_weak();
        let attachment_store = std::sync::Arc::clone(&ai_attachment_store);
        ui.on_ai_paste_attachments(move || {
            let Some(ui) = weak.upgrade() else { return; };
            if ui.get_ai_attachment_paste_busy() { return; }
            ui.set_ai_attachment_paste_busy(true);
            let worker_weak = weak.clone();
            let worker_store = std::sync::Arc::clone(&attachment_store);
            let spawn = thread::Builder::new()
                .name("ai-clipboard-attachments".into())
                .spawn(move || {
                    let result = darkboard_poc::ai_attachments::read_clipboard_attachments();
                    let _ = worker_weak.upgrade_in_event_loop(move |ui| {
                        ui.set_ai_attachment_paste_busy(false);
                        match result {
                            Ok(incoming) if incoming.is_empty() => {
                                let message = "No files or image found. Copy an image or files, then paste.";
                                ui.set_ai_local_status(message.into());
                                ui.set_codex_status_text(message.into());
                                ui.set_copilot_status_text(message.into());
                            }
                            Ok(incoming) => {
                                let result = worker_store
                                    .lock()
                                    .map_err(|_| "AI attachment storage is unavailable".to_string())
                                    .and_then(|mut current| {
                                        darkboard_poc::ai_attachments::try_extend(&mut current, incoming)?;
                                        Ok((
                                            darkboard_poc::ai_attachments::summary(&current),
                                            darkboard_poc::ai_attachments::context_preview(&current),
                                        ))
                                    });
                                match result {
                                    Ok((summary, preview)) => {
                                        ui.set_ai_attachment_text(summary.into());
                                        ui.set_ai_attachment_preview(preview.into());
                                    }
                                    Err(error) => {
                                        let message = format!("Could not attach clipboard content: {error}");
                                        ui.set_ai_local_status(message.clone().into());
                                        ui.set_codex_status_text(message.clone().into());
                                        ui.set_copilot_status_text(message.into());
                                    }
                                }
                            }
                            Err(error) => {
                                let message = format!("Could not paste image or files: {error}");
                                ui.set_ai_local_status(message.clone().into());
                                ui.set_codex_status_text(message.clone().into());
                                ui.set_copilot_status_text(message.into());
                            }
                        }
                    });
                });
            if let Err(error) = spawn {
                ui.set_ai_attachment_paste_busy(false);
                let message = format!("Could not read clipboard: {error}");
                ui.set_ai_local_status(message.clone().into());
                ui.set_codex_status_text(message.clone().into());
                ui.set_copilot_status_text(message.into());
            }
        });
        let attachment_store = std::sync::Arc::clone(&ai_attachment_store);
        let clear_weak = ui.as_weak();
        ui.on_ai_clear_attachments(move || {
            if let Ok(mut current) = attachment_store.lock() { current.clear(); }
            if let Some(ui) = clear_weak.upgrade() {
                ui.set_ai_attachment_text("".into());
                ui.set_ai_attachment_preview("".into());
                ui.set_ai_context_preview_open(false);
            }
        });
    };
    let mut media_artwork_cache = MediaArtworkCache::default();
    apply_media_snapshot(
        &ui,
        &media::MediaSnapshot::unavailable(),
        &mut media_artwork_cache,
    );
    apply_media_history(&ui, &lock_media_history(&media_history));
    apply_audio_snapshot(
        &ui,
        &darkboard_poc::audio::AudioSnapshot::unavailable("native provider not enabled"),
    );
    let lab_config = lab::LabConfig::load();
    let initial_lab_snapshot = if lab_config.services.is_empty() {
        lab::LabSnapshot::unconfigured()
    } else {
        lab::LabSnapshot::pending(&lab_config.services)
    };
    apply_lab_snapshot(&ui, &initial_lab_snapshot, &lab_config);
    apply_utility_rows(
        &ui,
        "",
        &launcher_shortcuts_state.borrow(),
        &lab_config,
        &notes_store.borrow(),
    );
    if let Some(error) = launcher_shortcuts_load_error {
        ui.set_utility_feedback(format!("Built-ins active · custom shortcuts unavailable: {error}").into());
    }
    let lab_config_state = Rc::new(RefCell::new(lab_config.clone()));
    let lab_snapshot_state = Rc::new(RefCell::new(Some(initial_lab_snapshot.clone())));
    if let Some(location) = weather_location.as_ref() {
        ui.set_weather_location_input(weather::location_input(location).into());
        ui.set_weather_location_coordinates_text(location.coordinates_label().into());
    }
    let weather_state = Rc::new(RefCell::new(WeatherUiState {
        cache_path: weather_cache_path,
        location: weather_location,
        snapshot: weather_snapshot,
        search_results: Vec::new(),
        #[cfg(all(feature = "weather-live", windows))]
        worker: None,
        #[cfg(all(feature = "weather-live", windows))]
        refresh: darkboard_poc::weather_live::WeatherRefresh::new(Instant::now()),
    }));
    #[cfg(all(windows, feature = "ai-local"))]
    let _ai_local = {
        let context_ui = ui.as_weak();
        let context_lab_config_state = Rc::clone(&lab_config_state);
        let context_lab_snapshot_state = Rc::clone(&lab_snapshot_state);
        let context_weather_state = Rc::clone(&weather_state);
        let context_notes_store = Rc::clone(&notes_store);
        let context_notes_selection = Rc::clone(&notes_selection);
        let context_clipboard_history = Rc::clone(&clipboard_history);
        let context_clipboard_selection = Rc::clone(&clipboard_selection);
        let tool_context: Rc<dyn Fn() -> darkboard_poc::ai_tools::ToolContext> = Rc::new(move || {
            let mut context = darkboard_poc::ai_tools::ToolContext::default();
            if let Some(ui) = context_ui.upgrade() {
                for (kind, target) in [
                    ("hardware", &mut context.hardware),
                    ("home-lab", &mut context.home_lab),
                ] {
                    if let Ok(attachment) = build_ai_context_attachment(
                        &ui,
                        kind,
                        &context_lab_config_state,
                        &context_lab_snapshot_state,
                        &context_weather_state,
                        &context_notes_store,
                        &context_notes_selection,
                        &context_clipboard_history,
                        &context_clipboard_selection,
                    ) {
                        *target = Some(darkboard_poc::ai_attachments::context_preview(
                            std::slice::from_ref(&attachment),
                        ));
                    }
                }
            }
            context.note_titles = context_notes_store
                .borrow()
                .notes()
                .iter()
                .take(64)
                .map(|note| notes::display_title(note).chars().take(120).collect())
                .collect();
            context
        });
        ai_ui::install(
            &ui,
            std::sync::Arc::clone(&ai_attachment_store),
            Rc::clone(&notify_user),
            tool_context,
        )
    };
    #[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
    {
        let weak = ui.as_weak();
        let attachment_store = std::sync::Arc::clone(&ai_attachment_store);
        let context_lab_config_state = Rc::clone(&lab_config_state);
        let context_lab_snapshot_state = Rc::clone(&lab_snapshot_state);
        let context_weather_state = Rc::clone(&weather_state);
        let context_notes_store = Rc::clone(&notes_store);
        let context_notes_selection = Rc::clone(&notes_selection);
        let context_clipboard_history = Rc::clone(&clipboard_history);
        let context_clipboard_selection = Rc::clone(&clipboard_selection);
        ui.on_ai_context_requested(move |kind| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let result = attach_ai_context(
                &ui,
                kind.as_str(),
                &attachment_store,
                &context_lab_config_state,
                &context_lab_snapshot_state,
                &context_weather_state,
                &context_notes_store,
                &context_notes_selection,
                &context_clipboard_history,
                &context_clipboard_selection,
            );
            match result {
                Ok((summary, preview)) => {
                    ui.set_ai_attachment_text(summary.into());
                    ui.set_ai_attachment_preview(preview.into());
                }
                Err(error) => {
                    let message = format!("Could not attach context: {error}");
                    ui.set_ai_local_status(message.clone().into());
                    ui.set_codex_status_text(message.clone().into());
                    ui.set_copilot_status_text(message.into());
                }
            }
        });
        let weak = ui.as_weak();
        let attachment_store = std::sync::Arc::clone(&ai_attachment_store);
        let lab_config_state = Rc::clone(&lab_config_state);
        let lab_snapshot_state = Rc::clone(&lab_snapshot_state);
        let weather_state = Rc::clone(&weather_state);
        let notes_store = Rc::clone(&notes_store);
        let notes_selection = Rc::clone(&notes_selection);
        let clipboard_history = Rc::clone(&clipboard_history);
        let clipboard_selection = Rc::clone(&clipboard_selection);
        ui.on_ai_prefill_requested(move |kind, suggestion| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let context_result = attach_ai_context(
                &ui,
                kind.as_str(),
                &attachment_store,
                &lab_config_state,
                &lab_snapshot_state,
                &weather_state,
                &notes_store,
                &notes_selection,
                &clipboard_history,
                &clipboard_selection,
            );
            match context_result {
                Ok((summary, preview)) => {
                    ui.set_ai_attachment_text(summary.into());
                    ui.set_ai_attachment_preview(preview.into());
                    ui.set_ai_context_preview_open(true);
                }
                Err(error) => {
                    // Drop the stale context so the UI does not imply the old
                    // context is still attached; user attachments are preserved.
                    if let Ok(mut current) = attachment_store.lock() {
                        darkboard_poc::ai_attachments::clear_context(&mut current);
                        ui.set_ai_attachment_text(darkboard_poc::ai_attachments::summary(&current).into());
                        ui.set_ai_attachment_preview(darkboard_poc::ai_attachments::context_preview(&current).into());
                    }
                    ui.set_ai_context_preview_open(false);
                    let message = format!("Could not attach context: {error}");
                    ui.set_ai_local_status(message.clone().into());
                    ui.set_codex_status_text(message.clone().into());
                    ui.set_copilot_status_text(message.into());
                    if kind == "note" {
                        ui.set_notes_open(false);
                    }
                    ui.invoke_tab_changed("AI".into());
                    return;
                }
            }
            if kind == "note" {
                ui.set_notes_open(false);
            }
            if ui.get_ai_local_draft().trim().is_empty() {
                ui.set_ai_local_draft(suggestion.clone());
            }
            if ui.get_prompt_text().trim().is_empty() {
                ui.set_prompt_text(suggestion.clone());
            }
            ui.invoke_tab_changed("AI".into());
        });
    }
    {
        let weak = ui.as_weak();
        let weather_state = Rc::clone(&weather_state);
        ui.on_save_weather_location(move |input| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut weather = weather_state.borrow_mut();
            let result = weather
                .location_from_input(input.as_str())
                .and_then(|location| {
                    weather
                        .save_selection(&ui, location)
                        .map_err(|error| error.to_string())
                });
            if let Err(error) = result {
                ui.set_weather_status_text(format!("Weather · invalid location: {error}").into());
            }
        });
    }
    #[cfg(all(feature = "weather-live", windows))]
    {
        let weak = ui.as_weak();
        let weather_state = Rc::clone(&weather_state);
        ui.on_search_weather(move |query| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut weather = weather_state.borrow_mut();
            let Some(worker) = weather.worker.as_ref() else {
                ui.set_weather_search_status("Weather search · provider is starting".into());
                return;
            };
            match worker.request_search(query.as_str()) {
                Ok(()) => {
                    weather.search_results.clear();
                    apply_weather_search_results(&ui, &weather.search_results);
                    ui.set_weather_search_status("Weather search · searching…".into());
                }
                Err(darkboard_poc::weather_live::WeatherRequestError::Invalid) => {
                    ui.set_weather_search_status(
                        "Weather search · enter a city or place name (max 80 characters)".into(),
                    );
                }
                Err(error) => {
                    ui.set_weather_search_status(
                        format!("Weather search · request unavailable: {error:?}").into(),
                    );
                }
            }
        });
    }
    #[cfg(not(all(feature = "weather-live", windows)))]
    {
        let weak = ui.as_weak();
        ui.on_search_weather(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.set_weather_search_status(
                    "Weather search · build with the optional weather-live feature".into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let weather_state = Rc::clone(&weather_state);
        ui.on_select_weather_location(move |input| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut weather = weather_state.borrow_mut();
            let Some(candidate) = input
                .parse::<usize>()
                .ok()
                .and_then(|index| weather.search_results.get(index))
            else {
                return;
            };
            let mut location = candidate.to_location();
            location.units = weather.units();
            if let Err(error) = weather.save_selection(&ui, location) {
                ui.set_weather_search_status(
                    format!("Weather search · could not save result: {error}").into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let weather_state = Rc::clone(&weather_state);
        ui.on_weather_units(move |value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut weather = weather_state.borrow_mut();
            let Some(mut location) = weather.location.clone() else {
                ui.set_weather_status_text("Weather · configure a location first".into());
                return;
            };
            location.units = weather::WeatherUnits::parse(value.as_str());
            if let Err(error) = weather.save_selection(&ui, location) {
                ui.set_weather_status_text(
                    format!("Weather · could not save units: {error}").into(),
                );
            }
        });
    }
    #[cfg(not(all(feature = "media-live", windows)))]
    {
        let weak = ui.as_weak();
        ui.on_media_action(move |action| {
            if let Some(ui) = weak.upgrade() {
                ui.set_media_status_text(
                    format!("Media · action unavailable until native provider: {action}").into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let selection_state = Rc::clone(&media_selection_state);
        let state = Rc::clone(&state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        #[cfg(all(feature = "media-live", windows))]
        let media_worker_slot = Rc::clone(&media_worker_slot);
        ui.on_media_selection(move |value| {
            let selection = media::MediaSelection::parse(value.as_str());
            *selection_state.borrow_mut() = selection.clone();
            #[cfg(all(feature = "media-live", windows))]
            if let Some(worker) = media_worker_slot.borrow().as_ref() {
                let _ = worker.set_selection(selection.clone());
            }
            let settings_snapshot = {
                let state = state.borrow();
                settings_snapshot(&state, &selection, *window_geometry_state.borrow())
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_media_selection_text(selection.label().into());
                ui.set_media_status_text(
                    format!("Media · session preference: {}", selection.label()).into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        #[cfg(all(feature = "media-live", windows))]
        let media_worker_slot = Rc::clone(&media_worker_slot);
        ui.on_media_seek(move |position| {
            #[cfg(not(all(feature = "media-live", windows)))]
            let _ = position;
            #[cfg(all(feature = "media-live", windows))]
            if let Some(worker) = media_worker_slot.borrow().as_ref() {
                if let Err(error) = worker.request_seek(position as f64) {
                    warn!("media seek request dropped: {error:?}");
                }
                return;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_media_status_text(
                    "Media · seeking unavailable until native provider".into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        #[cfg(all(feature = "media-live", windows))]
        let media_worker_slot = Rc::clone(&media_worker_slot);
        ui.on_audio_volume(move |percent| {
            #[cfg(not(all(feature = "media-live", windows)))]
            let _ = percent;
            #[cfg(all(feature = "media-live", windows))]
            if let Some(worker) = media_worker_slot.borrow().as_ref() {
                if let Err(error) = worker.request_volume(percent) {
                    warn!("audio volume request dropped: {error:?}");
                }
                return;
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_audio_status_text(
                    "Audio · volume control unavailable until native provider".into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let media_history = Arc::clone(&media_history);
        let media_history_path = media_history_path.clone();
        #[cfg(all(windows, feature = "media-live"))]
        let feedback_generation = Arc::clone(&media_history_feedback_generation);
        ui.on_clear_media_history(move || {
            #[cfg(all(windows, feature = "media-live"))]
            feedback_generation.fetch_add(1, Ordering::Relaxed);
            let mut history = lock_media_history(&media_history);
            history.clear();
            if let Err(error) = history.save_atomic(&media_history_path) {
                warn!("media history save failed: {error}");
            }
            if let Some(ui) = weak.upgrade() {
                apply_media_history(&ui, &history);
                ui.set_media_history_feedback_text("Listening history cleared".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_copy_media_history_text(move |text| {
            let feedback = utilities::copy_text(text.as_str())
                .unwrap_or_else(|error| format!("Could not copy history item: {error}"));
            if let Some(ui) = weak.upgrade() {
                ui.set_media_history_feedback_text(feedback.into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let media_history = Arc::clone(&media_history);
        #[cfg(all(windows, feature = "media-live"))]
        let media_history_path = media_history_path.clone();
        #[cfg(all(windows, feature = "media-live"))]
        let pending_lookups = Arc::clone(&pending_media_history_lookup);
        #[cfg(all(windows, feature = "media-live"))]
        let feedback_generation = Arc::clone(&media_history_feedback_generation);
        ui.on_open_media_history_video(move |history_index| {
            let Some(item) = usize::try_from(history_index)
                .ok()
                .and_then(|index| lock_media_history(&media_history).items().get(index).cloned())
            else {
                return;
            };

            if let Some(video_id) = item.youtube_video_id.as_deref() {
                #[cfg(all(windows, feature = "media-live"))]
                feedback_generation.fetch_add(1, Ordering::Relaxed);
                let feedback = utilities::open_youtube_video(video_id).unwrap_or_else(|error| {
                    format!("Could not open video: {error}")
                });
                if let Some(ui) = weak.upgrade() {
                    ui.set_media_history_feedback_text(feedback.into());
                }
                return;
            }

            #[cfg(all(windows, feature = "media-live"))]
            {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                {
                    let mut pending = pending_lookups
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if *pending {
                        ui.set_media_history_feedback_text(
                            "A browser-history lookup is already running; wait for it to finish."
                                .into(),
                        );
                        return;
                    }
                    *pending = true;
                }
                let feedback_request = feedback_generation.fetch_add(1, Ordering::Relaxed) + 1;
                ui.set_media_history_feedback_text(
                    "Checking local browser history for an exact match…".into(),
                );
                let weak = ui.as_weak();
                let history = Arc::clone(&media_history);
                let history_path = media_history_path.clone();
                let pending_for_worker = Arc::clone(&pending_lookups);
                let feedback_generation_for_worker = Arc::clone(&feedback_generation);
                let lookup_item = item.clone();
                let spawn_result = thread::Builder::new()
                    .name("youtube-history-lookup".into())
                    .spawn(move || {
                        let resolution =
                            darkboard_poc::browser_history::resolve_youtube_video_id(&lookup_item);
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            *pending_for_worker
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                            if feedback_generation_for_worker.load(Ordering::Relaxed)
                                != feedback_request
                            {
                                return;
                            }
                            let feedback = match resolution {
                                Ok(darkboard_poc::browser_history::Resolution::Found(video_id)) => {
                                    let mut history = lock_media_history(&history);
                                    if !history.cache_resolved_youtube_video_id(&lookup_item, &video_id) {
                                        "History changed during lookup; no video was opened.".to_string()
                                    } else {
                                        let save_error = history.save_atomic(&history_path).err();
                                        apply_media_history(&ui, &history);
                                        drop(history);
                                        match utilities::open_youtube_video(&video_id) {
                                            Ok(opened) => match save_error {
                                                Some(error) => format!(
                                                    "{opened}; link could not be saved: {error}"
                                                ),
                                                None => format!("{opened} · exact match saved"),
                                            },
                                            Err(error) => format!(
                                                "Exact match found, but could not open it: {error}"
                                            ),
                                        }
                                    }
                                }
                                Ok(darkboard_poc::browser_history::Resolution::NoMatch) => {
                                    "No exact recent YouTube match found; nothing opened.".to_string()
                                }
                                Ok(darkboard_poc::browser_history::Resolution::Ambiguous) => {
                                    "Several exact recent matches found; nothing opened.".to_string()
                                }
                                Err(darkboard_poc::browser_history::LookupError::NoBrowserProfiles) => {
                                    "No standard local profile found for this browser.".to_string()
                                }
                                Err(darkboard_poc::browser_history::LookupError::UnsupportedSource) => {
                                    "This item did not come from a supported browser.".to_string()
                                }
                                Err(darkboard_poc::browser_history::LookupError::BrowserHistoryUnreadable) => {
                                    "Could not safely read this browser history. Try again with the browser closed.".to_string()
                                }
                                Err(darkboard_poc::browser_history::LookupError::SystemSqliteUnavailable) => {
                                    "Local browser history lookup is unavailable on this Windows version.".to_string()
                                }
                            };
                            ui.set_media_history_feedback_text(feedback.into());
                        });
                    });
                if let Err(error) = spawn_result {
                    *pending_lookups
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                    ui.set_media_history_feedback_text(
                        format!("Could not start the history lookup: {error}").into(),
                    );
                }
            }

            #[cfg(not(all(windows, feature = "media-live")))]
            if let Some(ui) = weak.upgrade() {
                ui.set_media_history_feedback_text(
                    "YouTube history lookup is unavailable in this build.".into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let list = Rc::clone(&todo_list);
        let path = todo_path.clone();
        ui.on_todo_add(move |title| {
            let (feedback, success) = {
                let mut list = list.borrow_mut();
                match list.add(title.as_str()) {
                    Ok(()) => (save_todo_change(&list, &path, "Task added"), true),
                    Err(error) => (error.message().to_string(), false),
                }
            };
            if let Some(ui) = weak.upgrade() {
                if success { ui.set_todo_new_text("".into()); }
                apply_todo_state(&ui, &list.borrow(), &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let list = Rc::clone(&todo_list);
        let path = todo_path.clone();
        ui.on_todo_rename(move |index, title| {
            let Ok(index) = usize::try_from(index) else { return; };
            let (feedback, success) = {
                let mut list = list.borrow_mut();
                if index >= list.items().len() { return; }
                match list.rename(index, title.as_str()) {
                    Ok(()) => (save_todo_change(&list, &path, "Task updated"), true),
                    Err(error) => (error.message().to_string(), false),
                }
            };
            if let Some(ui) = weak.upgrade() {
                if success { ui.set_todo_new_text("".into()); ui.set_todo_edit_index(-1); }
                apply_todo_state(&ui, &list.borrow(), &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let list = Rc::clone(&todo_list);
        let path = todo_path.clone();
        ui.on_todo_toggle(move |index| {
            let feedback = {
                let mut list = list.borrow_mut();
                let Some(completed) = usize::try_from(index)
                    .ok()
                    .and_then(|index| list.toggle(index))
                else {
                    return;
                };
                save_todo_change(
                    &list,
                    &path,
                    if completed { "Task completed" } else { "Task reopened" },
                )
            };
            if let Some(ui) = weak.upgrade() {
                apply_todo_state(&ui, &list.borrow(), &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let list = Rc::clone(&todo_list);
        let path = todo_path.clone();
        ui.on_todo_delete(move |index| {
            let feedback = {
                let mut list = list.borrow_mut();
                let Ok(index) = usize::try_from(index) else {
                    return;
                };
                if !list.remove(index) {
                    return;
                }
                save_todo_change(&list, &path, "Task deleted")
            };
            if let Some(ui) = weak.upgrade() {
                apply_todo_state(&ui, &list.borrow(), &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let list = Rc::clone(&todo_list);
        let path = todo_path.clone();
        ui.on_todo_clear_completed(move || {
            let feedback = {
                let mut list = list.borrow_mut();
                let cleared = list.clear_completed();
                if cleared == 0 {
                    "No completed tasks to clear".to_string()
                } else {
                    save_todo_change(&list, &path, &format!("Cleared {cleared} completed tasks"))
                }
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_todo_edit_index(-1);
                ui.set_todo_new_text("".into());
                apply_todo_state(&ui, &list.borrow(), &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        ui.on_reminder_add(move |title, date, time| {
            let today = home::local_day_key();
            let now = home::local_time_label();
            let (feedback, added) = {
                let mut store = store.borrow_mut();
                match store.add(title.as_str(), date.as_str(), time.as_str(), &today, &now) {
                    Ok(()) => (save_reminder_change(&store, &path, "Reminder added"), true),
                    Err(error) => (error.message().to_string(), false),
                }
            };
            if let Some(ui) = weak.upgrade() {
                if added {
                    ui.set_reminder_new_title("".into());
                    ui.set_reminder_edit_index(-1);
                    let (date, time) = reminders::suggested_due(&today, &now, 15);
                    ui.set_reminder_date_text(date.into());
                    ui.set_reminder_time_text(time.into());
                }
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        ui.on_reminder_edit(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let Some(reminder) = store.borrow().items().get(index).cloned() else { return; };
            if let Some(ui) = weak.upgrade() {
                ui.set_reminder_edit_index(index as i32);
                ui.set_reminder_new_title(reminder.title.into());
                ui.set_reminder_date_text(reminder.due_date.into());
                ui.set_reminder_time_text(reminder.due_time.into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        ui.on_reminder_update(move |index, title, date, time| {
            let Ok(index) = usize::try_from(index) else { return; };
            let today = home::local_day_key();
            let now = home::local_time_label();
            let (feedback, updated) = {
                let mut store = store.borrow_mut();
                match store.update(index, title.as_str(), date.as_str(), time.as_str(), &today, &now) {
                    Ok(()) => (save_reminder_change(&store, &path, "Reminder updated"), true),
                    Err(error) => (error.message().to_string(), false),
                }
            };
            if let Some(ui) = weak.upgrade() {
                if updated {
                    ui.set_reminder_new_title("".into());
                    ui.set_reminder_edit_index(-1);
                    let (date, time) = reminders::suggested_due(&today, &now, 15);
                    ui.set_reminder_date_text(date.into());
                    ui.set_reminder_time_text(time.into());
                }
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        ui.on_reminder_complete(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let today = home::local_day_key();
            let now = home::local_time_label();
            let feedback = {
                let mut store = store.borrow_mut();
                if store.complete(index) {
                    save_reminder_change(&store, &path, "Reminder completed")
                } else {
                    "Reminder is no longer available".to_string()
                }
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_reminder_edit_index(-1);
                ui.set_reminder_new_title("".into());
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        ui.on_reminder_delete(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let today = home::local_day_key();
            let now = home::local_time_label();
            let feedback = {
                let mut store = store.borrow_mut();
                if store.delete(index) {
                    save_reminder_change(&store, &path, "Reminder deleted")
                } else {
                    "Reminder is no longer available".to_string()
                }
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_reminder_edit_index(-1);
                ui.set_reminder_new_title("".into());
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        ui.on_reminder_snooze(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let today = home::local_day_key();
            let now = home::local_time_label();
            let feedback = {
                let mut store = store.borrow_mut();
                if store.snooze(index, &today, &now) {
                    save_reminder_change(&store, &path, "Reminder snoozed for 10 minutes")
                } else {
                    "Only active reminders can be snoozed".to_string()
                }
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_reminder_edit_index(-1);
                ui.set_reminder_new_title("".into());
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let path = reminders_path.clone();
        ui.on_reminder_clear_completed(move || {
            let today = home::local_day_key();
            let now = home::local_time_label();
            let feedback = {
                let mut store = store.borrow_mut();
                let removed = store.clear_completed();
                if removed == 0 {
                    "No completed reminders to clear".to_string()
                } else {
                    save_reminder_change(&store, &path, &format!("Cleared {removed} completed reminders"))
                }
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_reminder_edit_index(-1);
                ui.set_reminder_new_title("".into());
                apply_reminder_state(&ui, &store.borrow(), &today, &now, &feedback);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&reminder_store);
        let set_sound = Rc::clone(&set_sound);
        ui.on_reminder_toggle_sound(move || {
            if let Some(ui) = weak.upgrade() {
                let enabled = !store.borrow().sound_enabled();
                set_sound(&ui, "reminders", enabled);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_log(move |amount_ml| {
            let now_ms = weather::now_ms();
            let feedback = record_water(
                &mut tracker.borrow_mut(),
                &path,
                &mut due.borrow_mut(),
                u32::try_from(amount_ml).unwrap_or_default(),
                now_ms,
            );
            if let Some(ui) = weak.upgrade() {
                ui.set_water_custom_amount_text("250".into());
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_log_custom(move |amount_text| {
            let now_ms = weather::now_ms();
            let amount_ml = amount_text.as_str().trim().parse::<u32>();
            let feedback = match amount_ml {
                Ok(amount_ml) => record_water(
                    &mut tracker.borrow_mut(),
                    &path,
                    &mut due.borrow_mut(),
                    amount_ml,
                    now_ms,
                ),
                Err(_) => "Enter a water amount in milliliters".to_string(),
            };
            if let Some(ui) = weak.upgrade() {
                if feedback.starts_with("Logged ") { ui.set_water_custom_amount_text("250".into()); }
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_undo(move || {
            let now_ms = weather::now_ms();
            let feedback = {
                let mut tracker = tracker.borrow_mut();
                if tracker.undo(now_ms) {
                    *due.borrow_mut() = false;
                    save_water_change(&tracker, &path, "Last drink removed")
                } else {
                    "There is no water entry to undo".to_string()
                }
            };
            if let Some(ui) = weak.upgrade() {
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_goal_adjust(move |delta_ml| {
            let now_ms = weather::now_ms();
            let feedback = {
                let mut tracker = tracker.borrow_mut();
                tracker.adjust_goal(delta_ml, now_ms);
                if tracker.total_ml() >= tracker.goal_ml() { *due.borrow_mut() = false; }
                save_water_change(&tracker, &path, "Daily goal updated")
            };
            if let Some(ui) = weak.upgrade() {
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_set_interval(move |value| {
            let now_ms = weather::now_ms();
            let minutes = value.as_str().trim().strip_suffix(" minutes")
                .and_then(|number| number.parse::<u16>().ok());
            let feedback = {
                let mut tracker = tracker.borrow_mut();
                match minutes {
                    Some(minutes) => match tracker.set_reminder_interval(minutes, now_ms) {
                        Ok(()) => save_water_change(&tracker, &path, "Reminder interval updated"),
                        Err(message) => message.to_string(),
                    },
                    None => "Choose a reminder interval from the list".to_string(),
                }
            };
            if let Some(ui) = weak.upgrade() {
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_toggle_reminders(move || {
            let now_ms = weather::now_ms();
            let feedback = {
                let mut tracker = tracker.borrow_mut();
                let enabled = !tracker.reminders_enabled();
                tracker.set_reminders_enabled(enabled, now_ms);
                if !enabled { *due.borrow_mut() = false; }
                save_water_change(&tracker, &path, if enabled { "Water reminders enabled" } else { "Water reminders paused" })
            };
            if let Some(ui) = weak.upgrade() {
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let set_sound = Rc::clone(&set_sound);
        ui.on_water_toggle_sound(move || {
            if let Some(ui) = weak.upgrade() {
                let enabled = !tracker.borrow().sound_enabled();
                set_sound(&ui, "water", enabled);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let tracker = Rc::clone(&water_tracker);
        let due = Rc::clone(&water_reminder_due);
        let path = water_path.clone();
        ui.on_water_snooze(move || {
            let now_ms = weather::now_ms();
            let feedback = {
                let mut tracker = tracker.borrow_mut();
                if tracker.snooze(now_ms) {
                    *due.borrow_mut() = false;
                    save_water_change(&tracker, &path, "Reminder snoozed for 15 minutes")
                } else {
                    "Enable reminders to snooze them".to_string()
                }
            };
            if let Some(ui) = weak.upgrade() {
                apply_water_state(&ui, &tracker.borrow(), *due.borrow(), &feedback, now_ms);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let query = Rc::clone(&notes_search_state);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let path = notes_path.clone();
        ui.on_notes_select(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let status = flush_pending_notes(&store, &path, &dirty, &clock);
            if let Some(ui) = weak.upgrade() {
                let selection = apply_notes_state(
                    &ui,
                    &store.borrow(),
                    Some(index),
                    query.borrow().as_str(),
                    &status,
                );
                *selected.borrow_mut() = selection;
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let query = Rc::clone(&notes_search_state);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let path = notes_path.clone();
        let launcher_shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config = Rc::clone(&lab_config_state);
        ui.on_notes_create(move || {
            let _ = flush_pending_notes(&store, &path, &dirty, &clock);
            let created = store.borrow_mut().create();
            match created {
                Ok(index) => {
                    *query.borrow_mut() = String::new();
                    *selected.borrow_mut() = Some(index);
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_simple_view(false);
                        ui.set_notes_search_text("".into());
                        let status = persist_notes_now(&store, &path, &dirty);
                        let selection = apply_notes_state(
                            &ui,
                            &store.borrow(),
                            Some(index),
                            "",
                            &status,
                        );
                        *selected.borrow_mut() = selection;
                        refresh_utility_rows_if_searching(
                            &ui,
                            &launcher_shortcuts,
                            &lab_config,
                            &store,
                        );
                    }
                }
                Err(error) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_save_status_text(error.message().into());
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let query = Rc::clone(&notes_search_state);
        let path = notes_path.clone();
        let launcher_shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config = Rc::clone(&lab_config_state);
        ui.on_notes_edit(move |title, body| {
            let Some(index) = *selected.borrow() else { return; };
            let (result, title_changed) = {
                let mut store = store.borrow_mut();
                let previous_title = store.notes().get(index).map(|note| note.title.clone());
                let result = store.update(index, title.as_str(), body.as_str());
                let next_title = store.notes().get(index).map(|note| note.title.as_str());
                let title_changed = result.is_ok() && previous_title.as_deref() != next_title;
                (result, title_changed)
            };
            match result {
                Ok(()) => {
                    *dirty.borrow_mut() = true;
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_save_status_text("Saving locally…".into());
                        ui.set_notes_rendered_body(render_notes_markdown(body.as_str()));
                        ui.set_notes_word_count_text(
                            format!("{} words", notes::word_count(body.as_str())).into(),
                        );
                    }
                    schedule_notes_autosave(
                        weak.clone(),
                        Rc::clone(&store),
                        path.clone(),
                        Rc::clone(&selected),
                        Rc::clone(&query),
                        Rc::clone(&dirty),
                        &clock,
                    );
                    if title_changed {
                        if let Some(ui) = weak.upgrade() {
                            refresh_utility_rows_if_searching(
                                &ui,
                                &launcher_shortcuts,
                                &lab_config,
                                &store,
                            );
                        }
                    }
                }
                Err(error) => {
                    let status = flush_pending_notes(&store, &path, &dirty, &clock);
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_save_status_text(
                            format!("{} · {}", error.message(), status).into(),
                        );
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let query = Rc::clone(&notes_search_state);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let path = notes_path.clone();
        ui.on_notes_search(move |value| {
            let status = flush_pending_notes(&store, &path, &dirty, &clock);
            *query.borrow_mut() = value.to_string();
            if let Some(ui) = weak.upgrade() {
                let selection = apply_notes_state(
                    &ui,
                    &store.borrow(),
                    *selected.borrow(),
                    value.as_str(),
                    &status,
                );
                *selected.borrow_mut() = selection;
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let query = Rc::clone(&notes_search_state);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let path = notes_path.clone();
        let launcher_shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config = Rc::clone(&lab_config_state);
        ui.on_notes_toggle_pin(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let _ = flush_pending_notes(&store, &path, &dirty, &clock);
            let pinned = match store.borrow_mut().toggle_pin(index) {
                Ok(pinned) => pinned,
                Err(error) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_save_status_text(error.message().into());
                    }
                    return;
                }
            };
            let status = persist_notes_now(&store, &path, &dirty);
            let status = if status == "Saved locally" {
                if pinned { "Pinned · saved locally" } else { "Unpinned · saved locally" }.to_string()
            } else {
                status
            };
            if let Some(ui) = weak.upgrade() {
                let selection = apply_notes_state(
                    &ui,
                    &store.borrow(),
                    *selected.borrow(),
                    query.borrow().as_str(),
                    &status,
                );
                *selected.borrow_mut() = selection;
                refresh_utility_rows_if_searching(
                    &ui,
                    &launcher_shortcuts,
                    &lab_config,
                    &store,
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let query = Rc::clone(&notes_search_state);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let path = notes_path.clone();
        let launcher_shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config = Rc::clone(&lab_config_state);
        ui.on_notes_delete(move |index| {
            let Ok(index) = usize::try_from(index) else { return; };
            let _ = flush_pending_notes(&store, &path, &dirty, &clock);
            let selected_before = *selected.borrow();
            if !store.borrow_mut().remove(index) {
                return;
            }
            let next_selection = {
                let store = store.borrow();
                let last_index = store.notes().len().checked_sub(1);
                match (selected_before, last_index) {
                    (_, None) => None,
                    (Some(current), Some(last)) if current == index => Some(index.min(last)),
                    (Some(current), Some(_)) if current > index => Some(current - 1),
                    (Some(current), Some(_)) => Some(current),
                    (None, Some(last)) => Some(index.min(last)),
                }
            };
            *selected.borrow_mut() = next_selection;
            let status = persist_notes_now(&store, &path, &dirty);
            if let Some(ui) = weak.upgrade() {
                let selection = apply_notes_state(
                    &ui,
                    &store.borrow(),
                    next_selection,
                    query.borrow().as_str(),
                    &status,
                );
                *selected.borrow_mut() = selection;
                refresh_utility_rows_if_searching(
                    &ui,
                    &launcher_shortcuts,
                    &lab_config,
                    &store,
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let store = Rc::clone(&notes_store);
        let selected = Rc::clone(&notes_selection);
        let query = Rc::clone(&notes_search_state);
        let dirty = Rc::clone(&notes_dirty);
        let clock = Rc::clone(&notes_save_clock);
        let path = notes_path.clone();
        ui.on_notes_insert_template(move |kind| {
            let Some(index) = *selected.borrow() else { return; };
            let _ = flush_pending_notes(&store, &path, &dirty, &clock);
            match store.borrow_mut().append_template(index, kind.as_str()) {
                Ok(body) => {
                    *dirty.borrow_mut() = true;
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_body_text(body.clone().into());
                        ui.set_notes_rendered_body(render_notes_markdown(&body));
                        ui.set_notes_word_count_text(
                            format!("{} words", notes::word_count(&body)).into(),
                        );
                        ui.set_notes_save_status_text("Saving locally…".into());
                    }
                    schedule_notes_autosave(
                        weak.clone(),
                        Rc::clone(&store),
                        path.clone(),
                        Rc::clone(&selected),
                        Rc::clone(&query),
                        Rc::clone(&dirty),
                        &clock,
                    );
                }
                Err(error) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notes_save_status_text(error.message().into());
                    }
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_note_link(move |url| {
            if let Err(error) = utilities::open_lab_service_url(url.as_str()) {
                warn!("Notes link could not be opened: {error}");
                if let Some(ui) = weak.upgrade() {
                    ui.set_notes_save_status_text(format!("Link not opened: {error}").into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        ui.on_clipboard_search(move |value| {
            *query.borrow_mut() = value.to_string();
            if let Some(ui) = weak.upgrade() {
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    *capture_enabled.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let selection = Rc::clone(&clipboard_selection);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        ui.on_clipboard_select(move |index| {
            let Some(index) = usize::try_from(index).ok().filter(|index| *index < history.borrow().entries().len()) else {
                return;
            };
            let selected = {
                let mut selection = selection.borrow_mut();
                if *selection == Some(index) {
                    *selection = None;
                } else {
                    *selection = Some(index);
                }
                *selection
            };
            *status.borrow_mut() = if selected.is_some() {
                "Clipboard item selected for AI context".to_string()
            } else {
                "Clipboard context selection cleared".to_string()
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_clipboard_selected_index(selected.map_or(-1, |index| index as i32));
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    *capture_enabled.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        ui.on_clipboard_copy(move |index| {
            let copied = usize::try_from(index)
                .ok()
                .and_then(|index| history.borrow().text_at(index).map(str::to_owned))
                .ok_or_else(|| "Clipboard item is no longer available".to_string())
                .and_then(|text| utilities::copy_text(&text));
            *status.borrow_mut() = match copied {
                Ok(message) => message,
                Err(error) => format!("Copy failed: {error}"),
            };
            if let Some(ui) = weak.upgrade() {
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    *capture_enabled.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let selection = Rc::clone(&clipboard_selection);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        ui.on_clipboard_toggle_pin(move |index| {
            let Some(pinned) = usize::try_from(index)
                .ok()
                .and_then(|index| history.borrow_mut().toggle_pin(index))
            else {
                return;
            };
            *selection.borrow_mut() = None;
            *status.borrow_mut() = if pinned {
                "Clip pinned at the top".to_string()
            } else {
                "Clip unpinned".to_string()
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_clipboard_selected_index(-1);
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    *capture_enabled.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let selection = Rc::clone(&clipboard_selection);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        ui.on_clipboard_delete(move |index| {
            let deleted_index = usize::try_from(index).ok();
            let deleted = deleted_index.is_some_and(|index| history.borrow_mut().remove(index));
            if !deleted {
                return;
            }
            if let Some(deleted_index) = deleted_index {
                let mut selected = selection.borrow_mut();
                *selected = match *selected {
                    Some(index) if index == deleted_index => None,
                    Some(index) if index > deleted_index => Some(index - 1),
                    other => other,
                };
            }
            *status.borrow_mut() = "Clip removed from history".to_string();
            if let Some(ui) = weak.upgrade() {
                ui.set_clipboard_selected_index(
                    selection
                        .borrow()
                        .map_or(-1, |index| i32::try_from(index).unwrap_or(-1)),
                );
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    *capture_enabled.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let selection = Rc::clone(&clipboard_selection);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        ui.on_clipboard_clear(move || {
            history.borrow_mut().clear();
            *selection.borrow_mut() = None;
            *status.borrow_mut() = "Clipboard history cleared".to_string();
            if let Some(ui) = weak.upgrade() {
                ui.set_clipboard_selected_index(-1);
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    *capture_enabled.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        let baseline = Rc::clone(&clipboard_baseline);
        ui.on_clipboard_toggle_capture(move || {
            let enabled = {
                let mut enabled = capture_enabled.borrow_mut();
                *enabled = !*enabled;
                *enabled
            };
            baseline.borrow_mut().reset(enabled);
            *status.borrow_mut() = match clipboard::save_capture_enabled(&clipboard_capture_path, enabled) {
                Ok(()) => clipboard_capture_status(enabled).to_string(),
                Err(error) => {
                    warn!("could not save clipboard capture preference: {error}");
                    if enabled {
                        "Capture on for this session · could not save the preference".to_string()
                    } else {
                        "Capture paused for this session · could not save the preference".to_string()
                    }
                }
            };
            if let Some(ui) = weak.upgrade() {
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    enabled,
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let completed = Rc::clone(&calculator_completed);
        ui.on_calculator_expression_changed(move |expression| {
            *completed.borrow_mut() = false;
            if let Some(ui) = weak.upgrade() {
                let too_long = expression.chars().count() > 128;
                let expression: String = expression.chars().take(128).collect();
                if too_long {
                    ui.set_calculator_expression(expression.clone().into());
                }
                update_calculator_preview(&ui, &expression);
                if too_long {
                    ui.set_calculator_status_text("Expression limit: 128 characters".into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let completed = Rc::clone(&calculator_completed);
        ui.on_calculator_key(move |key| {
            let Some(ui) = weak.upgrade() else { return; };
            let key = key.as_str();
            let mut expression = ui.get_calculator_expression().to_string();

            match key {
                "clear" => {
                    expression = "0".to_string();
                    *completed.borrow_mut() = false;
                    ui.set_calculator_expression(expression.into());
                    ui.set_calculator_result_text("0".into());
                    ui.set_calculator_status_text("Ready".into());
                    return;
                }
                "equals" => match calculator::evaluate(&expression) {
                    Ok(value) => {
                        expression = calculator::format_result(value);
                        ui.set_calculator_expression(expression.clone().into());
                        ui.set_calculator_result_text(expression.into());
                        ui.set_calculator_status_text("Result".into());
                        *completed.borrow_mut() = true;
                    }
                    Err(message) => {
                        ui.set_calculator_result_text("Error".into());
                        ui.set_calculator_status_text(message.into());
                        *completed.borrow_mut() = false;
                    }
                },
                "backspace" => {
                    expression.pop();
                    if expression.is_empty() {
                        expression = "0".to_string();
                    }
                    *completed.borrow_mut() = false;
                    ui.set_calculator_expression(expression.clone().into());
                    update_calculator_preview(&ui, &expression);
                }
                "sign" => {
                    expression = calculator::toggle_calculator_sign(&expression);
                    *completed.borrow_mut() = false;
                    ui.set_calculator_expression(expression.clone().into());
                    update_calculator_preview(&ui, &expression);
                }
                _ => {
                    let starts_new = *completed.borrow()
                        && (key == "." || (key.len() == 1 && key.as_bytes()[0].is_ascii_digit()));
                    if starts_new {
                        expression = "0".to_string();
                    }
                    let Some(next) = calculator::append_calculator_key(&expression, key) else {
                        return;
                    };
                    if next.chars().count() > 128 {
                        ui.set_calculator_status_text("Expression limit: 128 characters".into());
                        return;
                    }
                    expression = next;
                    *completed.borrow_mut() = false;
                    ui.set_calculator_expression(expression.clone().into());
                    update_calculator_preview(&ui, &expression);
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let config_state = Rc::clone(&lab_config_state);
        ui.on_edit_lab_settings(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_editor_open()
                || ui.get_lab_settings_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                return;
            }
            let config = config_state.borrow().clone();
            ui.set_lab_settings_title(config.title.into());
            ui.set_lab_settings_subtitle(config.subtitle.into());
            ui.set_lab_settings_interval_seconds((config.interval_ms / 1_000).to_string().into());
            ui.set_lab_settings_error("".into());
            ui.set_lab_settings_open(true);
        });
    }
    {
        let weak = ui.as_weak();
        let config_state = Rc::clone(&lab_config_state);
        let snapshot_state = Rc::clone(&lab_snapshot_state);
        ui.on_save_lab_settings(move |title, subtitle, interval_seconds| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_editor_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                ui.set_lab_settings_error("Wait for the current Home Lab operation to finish.".into());
                return;
            }
            let title = title.trim();
            let subtitle = subtitle.trim();
            let interval = match interval_seconds.trim().parse::<u64>() {
                Ok(interval) if (15..=600).contains(&interval) => interval,
                _ => {
                    ui.set_lab_settings_error("Set the probe interval to a number from 15 to 600 seconds.".into());
                    return;
                }
            };
            if title.is_empty() {
                ui.set_lab_settings_error("Enter a display name for Home Lab.".into());
                return;
            }
            if title.chars().count() > 64 || subtitle.chars().count() > 160 {
                ui.set_lab_settings_error("The name is limited to 64 characters and the subtitle to 160.".into());
                return;
            }

            let mut config = config_state.borrow().clone();
            config.title = title.to_string();
            config.subtitle = subtitle.to_string();
            config.interval_ms = interval * 1_000;
            match persist_lab_config(
                &ui,
                &config_state,
                &snapshot_state,
                config,
                "Saved Home Lab settings.",
            ) {
                Ok(()) => {
                    ui.set_lab_settings_open(false);
                    ui.set_lab_settings_error("".into());
                    ui.invoke_refresh_lab();
                }
                Err(error) => ui.set_lab_settings_error(error.into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_add_lab_service(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_editor_open()
                || ui.get_lab_settings_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                ui.set_lab_action_feedback("Wait for the current Home Lab operation to finish.".into());
                return;
            }
            prepare_lab_service_editor(&ui, None);
        });
    }
    {
        let weak = ui.as_weak();
        let config_state = Rc::clone(&lab_config_state);
        ui.on_edit_lab_service(move |service_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_editor_open()
                || ui.get_lab_settings_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                ui.set_lab_action_feedback("Wait for the current Home Lab operation to finish.".into());
                return;
            }
            let service = config_state
                .borrow()
                .services
                .iter()
                .find(|service| service.id == service_id.as_str())
                .cloned();
            if let Some(service) = service {
                prepare_lab_service_editor(&ui, Some(&service));
            } else {
                ui.set_lab_action_feedback("That service is no longer in the inventory.".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let config_state = Rc::clone(&lab_config_state);
        let snapshot_state = Rc::clone(&lab_snapshot_state);
        ui.on_save_lab_service(move |service_id, name, category, description, ports, url, health_url, kind| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_settings_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                ui.set_lab_editor_error("Wait for the current Home Lab operation to finish.".into());
                return;
            }

            let mut config = config_state.borrow().clone();
            let requested_id = service_id.trim();
            let existing = if requested_id.is_empty() {
                None
            } else {
                config.services.iter().find(|service| service.id == requested_id).cloned()
            };
            if !requested_id.is_empty() && existing.is_none() {
                ui.set_lab_editor_error("That service is no longer in the inventory. Close the editor and try again.".into());
                return;
            }
            let id = if requested_id.is_empty() {
                lab_service_id_for_name(&config, name.as_str())
            } else {
                requested_id.to_string()
            };
            let mut service = existing.unwrap_or_else(|| lab::LabService::new(id.clone(), name.to_string(), url.to_string()));
            service.id = id;
            service.name = name.to_string();
            service.category = category.to_string();
            service.description = description.to_string();
            service.ports = ports.to_string();
            service.url = url.to_string();
            service.health_url = health_url.to_string();
            service.kind = lab::ProbeKind::parse(kind.as_str());

            if let Err(error) = config.upsert_service(service.clone()) {
                ui.set_lab_editor_error(error.into());
                return;
            }
            let feedback = format!("Saved {} · updating checks…", service.name);
            match persist_lab_config(&ui, &config_state, &snapshot_state, config, &feedback) {
                Ok(()) => {
                    ui.set_lab_editor_open(false);
                    ui.set_lab_delete_confirming(false);
                    ui.set_lab_editor_error("".into());
                    ui.set_lab_expanded_service_id("".into());
                    ui.invoke_refresh_lab();
                }
                Err(error) => ui.set_lab_editor_error(error.into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let config_state = Rc::clone(&lab_config_state);
        let snapshot_state = Rc::clone(&lab_snapshot_state);
        ui.on_delete_lab_service(move |service_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_settings_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                ui.set_lab_editor_error("Wait for the current Home Lab operation to finish.".into());
                return;
            }
            let mut config = config_state.borrow().clone();
            if !config.remove_service(service_id.as_str()) {
                ui.set_lab_editor_error("That service is no longer in the inventory.".into());
                return;
            }
            match persist_lab_config(
                &ui,
                &config_state,
                &snapshot_state,
                config,
                "Removed service · updating checks…",
            ) {
                Ok(()) => {
                    ui.set_lab_editor_open(false);
                    ui.set_lab_delete_confirming(false);
                    ui.set_lab_editor_error("".into());
                    ui.set_lab_expanded_service_id("".into());
                    ui.invoke_refresh_lab();
                }
                Err(error) => ui.set_lab_editor_error(error.into()),
            }
        });
    }
    {
        let config_state = Rc::clone(&lab_config_state);
        let snapshot_state = Rc::clone(&lab_snapshot_state);
        let weak = ui.as_weak();
        ui.on_lab_config_imported(move |json| {
            let config = match lab::LabConfig::parse_import(json.as_str()) {
                Ok(config) => config,
                Err(error) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_lab_action_feedback(
                            format!("Could not apply imported Home Lab config: {error}").into(),
                        );
                    }
                    return;
                }
            };
            let snapshot = if config.services.is_empty() {
                lab::LabSnapshot::unconfigured()
            } else {
                lab::LabSnapshot::pending(&config.services)
            };
            *config_state.borrow_mut() = config.clone();
            *snapshot_state.borrow_mut() = Some(snapshot.clone());
            if let Some(ui) = weak.upgrade() {
                ui.set_lab_checking_service_id("".into());
                apply_lab_snapshot(&ui, &snapshot, &config);
                ui.set_lab_action_feedback(
                    format!("Imported {} Home Lab service(s) · updating checks…", config.services.len())
                        .into(),
                );
                ui.invoke_refresh_lab();
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_import_lab_config(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy()
                || ui.get_lab_editor_open()
                || ui.get_lab_settings_open()
                || !ui.get_lab_checking_service_id().is_empty()
            {
                return;
            }
            ui.set_lab_config_transfer_busy(true);
            ui.set_lab_action_feedback("Select a Home Lab JSON configuration to import.".into());
            let weak = ui.as_weak();
            let spawn = thread::Builder::new()
                .name("darkboard-home-lab-import".into())
                .spawn(move || {
                    let result: Result<Option<(String, String)>, String> =
                        settings_file_picker::choose_home_lab_config_file(
                            settings_file_picker::SettingsFileAction::Import,
                        )
                        .and_then(|choice| match choice {
                            Some(path) => {
                                let config = lab::LabConfig::read_import(&path)?;
                                let json = serde_json::to_string(&config)
                                    .map_err(|error| format!("Could not prepare Home Lab config: {error}"))?;
                                config
                                    .save_atomic(&lab::config_path())
                                    .map_err(|error| format!("Could not save Home Lab config: {error}"))?;
                                let name = path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "configuration".into());
                                Ok(Some((name, json)))
                            }
                            None => Ok(None),
                        });
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_lab_config_transfer_busy(false);
                        match result {
                            Ok(Some((name, json))) => {
                                ui.set_lab_action_feedback(format!("Imported {name} · applying configuration…").into());
                                ui.invoke_lab_config_imported(json.into());
                            }
                            Ok(None) => ui.set_lab_action_feedback("Import cancelled.".into()),
                            Err(error) => ui.set_lab_action_feedback(error.into()),
                        }
                    });
                });
            if let Err(error) = spawn {
                ui.set_lab_config_transfer_busy(false);
                ui.set_lab_action_feedback(
                    format!("Could not start Home Lab import: {error}").into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let config_state = Rc::clone(&lab_config_state);
        ui.on_export_lab_config(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_lab_config_transfer_busy() || ui.get_lab_editor_open() || ui.get_lab_settings_open() {
                return;
            }
            let config = config_state.borrow().clone();
            ui.set_lab_config_transfer_busy(true);
            ui.set_lab_action_feedback("Choose where to export this Home Lab configuration.".into());
            let weak = ui.as_weak();
            let spawn = thread::Builder::new()
                .name("darkboard-home-lab-export".into())
                .spawn(move || {
                    let result: Result<Option<String>, String> =
                        settings_file_picker::choose_home_lab_config_file(
                            settings_file_picker::SettingsFileAction::Export,
                        )
                        .and_then(|choice| match choice {
                            Some(path) => config
                                .save_atomic(&path)
                                .map(|()| {
                                    Some(
                                        path.file_name()
                                            .map(|name| name.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| "configuration".into()),
                                    )
                                })
                                .map_err(|error| format!("Could not export Home Lab config: {error}")),
                            None => Ok(None),
                        });
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_lab_config_transfer_busy(false);
                        match result {
                            Ok(Some(name)) => ui.set_lab_action_feedback(
                                format!("Exported {name} · update endpoint hosts on the target PC.").into(),
                            ),
                            Ok(None) => ui.set_lab_action_feedback("Export cancelled.".into()),
                            Err(error) => ui.set_lab_action_feedback(error.into()),
                        }
                    });
                });
            if let Err(error) = spawn {
                ui.set_lab_config_transfer_busy(false);
                ui.set_lab_action_feedback(
                    format!("Could not start Home Lab export: {error}").into(),
                );
            }
        });
    }
    #[cfg(not(all(feature = "lab-live", windows)))]
    {
        let weak = ui.as_weak();
        ui.on_refresh_lab(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_lab_status_text("Home Lab · live checks not enabled".into());
                ui.set_lab_checked_text(
                    "Inventory is available · no network request started".into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let config = Rc::clone(&lab_config_state);
        let snapshot = Rc::clone(&lab_snapshot_state);
        ui.on_lab_filter_changed(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let config = config.borrow().clone();
            let snapshot = snapshot
                .borrow()
                .clone()
                .unwrap_or_else(|| lab::LabSnapshot::pending(&config.services));
            apply_lab_snapshot(&ui, &snapshot, &config);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_open_lab_service(move |url| {
            let result = utilities::open_lab_service_url(url.as_str());
            if let Some(ui) = weak.upgrade() {
                ui.set_lab_action_feedback(
                    result
                        .unwrap_or_else(|error| format!("Could not open service: {error}"))
                        .into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config = Rc::clone(&lab_config_state);
        let notes_store = Rc::clone(&notes_store);
        ui.on_search_utilities(move |query| {
            if let Some(ui) = weak.upgrade() {
                apply_utility_rows(
                    &ui,
                    query.as_str(),
                    &shortcuts.borrow(),
                    &lab_config.borrow(),
                    &notes_store.borrow(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config_state = Rc::clone(&lab_config_state);
        let notes_store = Rc::clone(&notes_store);
        let notes_selection = Rc::clone(&notes_selection);
        let notes_search_state = Rc::clone(&notes_search_state);
        let notes_dirty = Rc::clone(&notes_dirty);
        let notes_save_clock = Rc::clone(&notes_save_clock);
        let notes_path = notes_path.clone();
        ui.on_open_utility(move |row| {
            if let Some(index) = utilities::note_index_from_row(row.as_str()) {
                let title = notes_store
                    .borrow()
                    .notes()
                    .get(index)
                    .map(|note| notes::display_title(note).to_string());
                let Some(title) = title else {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_utility_feedback("The selected note no longer exists".into());
                    }
                    return;
                };
                let status = flush_pending_notes(
                    &notes_store,
                    &notes_path,
                    &notes_dirty,
                    &notes_save_clock,
                );
                *notes_search_state.borrow_mut() = String::new();
                *notes_selection.borrow_mut() = Some(index);
                if let Some(ui) = weak.upgrade() {
                    ui.set_notes_search_text("".into());
                    ui.set_notes_open(true);
                    let selection = {
                        let store = notes_store.borrow();
                        apply_notes_state(&ui, &store, Some(index), "", &status)
                    };
                    *notes_selection.borrow_mut() = selection;
                    ui.set_utility_feedback(format!("Opened note: {title}").into());
                }
                return;
            }
            if let Some(id) = utilities::lab_service_id_from_row(row.as_str()) {
                let service = lab_config_state
                    .borrow()
                    .services
                    .iter()
                    .find(|service| service.id == id)
                    .cloned();
                let result = match service {
                    None => Err("The selected Home Lab service no longer exists.".to_string()),
                    Some(service) if service.url.trim().is_empty() => {
                        Err("This Home Lab service is internal-only and has no browser URL.".to_string())
                    }
                    Some(service) => utilities::open_lab_service_url(&service.url),
                };
                if let Some(ui) = weak.upgrade() {
                    ui.set_utility_feedback(
                        result
                            .unwrap_or_else(|error| format!("Utility unavailable: {error}"))
                            .into(),
                    );
                }
                return;
            }
            if let Some(id) = utilities::custom_id_from_row(row.as_str()) {
                let result = shortcuts
                    .borrow()
                    .find(id)
                    .ok_or_else(|| "The selected launcher shortcut no longer exists.".to_string())
                    .and_then(utilities::launch_custom);
                if let Some(ui) = weak.upgrade() {
                    ui.set_utility_feedback(
                        result
                            .unwrap_or_else(|error| format!("Utility unavailable: {error}"))
                            .into(),
                    );
                }
                return;
            }
            if utilities::id_from_row(row.as_str()) == Some("terminal") {
                if let Some(ui) = weak.upgrade() {
                    close_tool_panels(&ui);
                    ui.set_terminal_open(true);
                }
                return;
            }
            let result = utilities::launch_from_row(row.as_str());
            if let Some(ui) = weak.upgrade() {
                ui.set_utility_feedback(
                    result
                        .unwrap_or_else(|error| format!("Utility unavailable: {error}"))
                        .into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config_state = Rc::clone(&lab_config_state);
        let notes_store = Rc::clone(&notes_store);
        let save_lock = Arc::clone(&launcher_shortcuts_save_lock);
        let save_generation = Arc::clone(&launcher_shortcuts_save_generation);
        let path = launcher_shortcuts_path.clone();
        ui.on_launcher_shortcut_save(move |id, title, kind, target| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let kind = match utilities::LauncherShortcutKind::parse(kind.as_str()) {
                Ok(kind) => kind,
                Err(error) => {
                    ui.set_utility_editor_error(error.into());
                    return;
                }
            };
            let result = {
                let mut shortcuts = shortcuts.borrow_mut();
                if id.trim().is_empty() {
                    shortcuts.add(title.as_str(), kind, target.as_str()).map(|_| ())
                } else {
                    shortcuts.update(id.as_str(), title.as_str(), kind, target.as_str())
                }
            };
            match result {
                Ok(()) => {
                    ui.set_utility_editor_error("".into());
                    ui.set_utility_editor_open(false);
                    let query = ui.get_utility_search().to_string();
                    apply_utility_rows(
                        &ui,
                        &query,
                        &shortcuts.borrow(),
                        &lab_config_state.borrow(),
                        &notes_store.borrow(),
                    );
                    save_launcher_shortcuts_async(
                        &ui,
                        &shortcuts.borrow(),
                        &path,
                        &save_lock,
                        &save_generation,
                    );
                }
                Err(error) => ui.set_utility_editor_error(error.into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config_state = Rc::clone(&lab_config_state);
        let notes_store = Rc::clone(&notes_store);
        let save_lock = Arc::clone(&launcher_shortcuts_save_lock);
        let save_generation = Arc::clone(&launcher_shortcuts_save_generation);
        let path = launcher_shortcuts_path.clone();
        ui.on_launcher_shortcut_favorite(move |row| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Some(id) = utilities::custom_id_from_row(row.as_str()) else {
                ui.set_utility_feedback("The selected custom shortcut is invalid".into());
                return;
            };
            let result = shortcuts.borrow_mut().toggle_favorite(id);
            match result {
                Ok(_) => {
                    let query = ui.get_utility_search().to_string();
                    apply_utility_rows(
                        &ui,
                        &query,
                        &shortcuts.borrow(),
                        &lab_config_state.borrow(),
                        &notes_store.borrow(),
                    );
                    save_launcher_shortcuts_async(
                        &ui,
                        &shortcuts.borrow(),
                        &path,
                        &save_lock,
                        &save_generation,
                    );
                }
                Err(error) => ui.set_utility_feedback(error.into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        let shortcuts = Rc::clone(&launcher_shortcuts_state);
        ui.on_launcher_shortcut_edit(move |row| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Some(id) = utilities::custom_id_from_row(row.as_str()) else {
                ui.set_utility_feedback("The selected custom shortcut is invalid".into());
                return;
            };
            let Some(shortcut) = shortcuts.borrow().find(id).cloned() else {
                ui.set_utility_feedback("The selected launcher shortcut no longer exists".into());
                return;
            };
            ui.set_utility_editor_id(shortcut.id.into());
            ui.set_utility_editor_title(shortcut.title.into());
            ui.set_utility_editor_kind(
                match shortcut.kind {
                    utilities::LauncherShortcutKind::Application => "application",
                    utilities::LauncherShortcutKind::Folder => "folder",
                    utilities::LauncherShortcutKind::Url => "url",
                }
                .into(),
            );
            ui.set_utility_editor_target(shortcut.target.into());
            ui.set_utility_editor_error("".into());
            ui.set_utility_editor_open(true);
        });
    }
    {
        let weak = ui.as_weak();
        let shortcuts = Rc::clone(&launcher_shortcuts_state);
        let lab_config_state = Rc::clone(&lab_config_state);
        let notes_store = Rc::clone(&notes_store);
        let save_lock = Arc::clone(&launcher_shortcuts_save_lock);
        let save_generation = Arc::clone(&launcher_shortcuts_save_generation);
        let path = launcher_shortcuts_path.clone();
        ui.on_launcher_shortcut_delete(move |row| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Some(id) = utilities::custom_id_from_row(row.as_str()) else {
                ui.set_utility_feedback("The selected custom shortcut is invalid".into());
                return;
            };
            let removed = shortcuts.borrow_mut().remove(id);
            if removed {
                let query = ui.get_utility_search().to_string();
                apply_utility_rows(
                    &ui,
                    &query,
                    &shortcuts.borrow(),
                    &lab_config_state.borrow(),
                    &notes_store.borrow(),
                );
                save_launcher_shortcuts_async(
                    &ui,
                    &shortcuts.borrow(),
                    &path,
                    &save_lock,
                    &save_generation,
                );
            } else {
                ui.set_utility_feedback("The selected launcher shortcut no longer exists".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_launcher_shortcut_close(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_utility_editor_error("".into());
                ui.set_utility_editor_open(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_copy_system_info(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_utility_feedback(
                    utilities::copy_system_info()
                        .unwrap_or_else(|error| format!("Copy failed: {error}"))
                        .into(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let session = Rc::clone(&focus_timer);
        let clock = Rc::clone(&focus_timer_clock);
        ui.on_timer_preset(move |preset| {
            let (mode, duration) = match preset.as_str() {
                "short" => ("Short break", 5 * 60),
                "long" => ("Long break", 15 * 60),
                _ => ("Focus", 25 * 60),
            };
            clock.stop();
            let snapshot = {
                let mut session = session.borrow_mut();
                session.mode = mode;
                session.total_seconds = duration;
                session.remaining_seconds = duration;
                session.running = false;
                session.clone()
            };
            if let Some(ui) = weak.upgrade() {
                apply_focus_timer(&ui, &snapshot);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let session = Rc::clone(&focus_timer);
        let set_sound = Rc::clone(&set_sound);
        ui.on_timer_sound_toggle(move || {
            if let Some(ui) = weak.upgrade() {
                let enabled = !session.borrow().sound_enabled;
                set_sound(&ui, "timer", enabled);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let session = Rc::clone(&focus_timer);
        let clock = Rc::clone(&focus_timer_clock);
        ui.on_timer_set_custom(move |minutes, seconds| {
            let total_seconds = match parse_custom_timer_duration(minutes.as_str(), seconds.as_str()) {
                Ok(duration) => duration,
                Err(message) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_timer_status_text(message.into());
                    }
                    return;
                }
            };
            clock.stop();
            let snapshot = {
                let mut session = session.borrow_mut();
                session.mode = "Custom";
                session.total_seconds = total_seconds;
                session.remaining_seconds = total_seconds;
                session.running = false;
                session.clone()
            };
            if let Some(ui) = weak.upgrade() {
                apply_focus_timer(&ui, &snapshot);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let session = Rc::clone(&focus_timer);
        let clock = Rc::clone(&focus_timer_clock);
        let notify_user = Rc::clone(&notify_user);
        ui.on_timer_control(move |action| {
            let snapshot = {
                let mut session = session.borrow_mut();
                match action.as_str() {
                    "start" => {
                        if session.remaining_seconds == 0 {
                            session.remaining_seconds = session.total_seconds;
                        }
                        session.running = true;
                    }
                    "pause" => session.running = false,
                    "reset" => {
                        session.remaining_seconds = session.total_seconds;
                        session.running = false;
                    }
                    _ => return,
                }
                session.clone()
            };
            if let Some(ui) = weak.upgrade() {
                apply_focus_timer(&ui, &snapshot);
            }
            if !snapshot.running {
                clock.stop();
                return;
            }
            let notify_user = Rc::clone(&notify_user);
            let clock_weak = Rc::downgrade(&clock);
            let session = Rc::clone(&session);
            let weak = weak.clone();
            clock.start(TimerMode::Repeated, Duration::from_secs(1), move || {
                let snapshot = {
                    let mut session = session.borrow_mut();
                    if !session.running {
                        return;
                    }
                    session.remaining_seconds = session.remaining_seconds.saturating_sub(1);
                    if session.remaining_seconds == 0 {
                        session.running = false;
                    }
                    session.clone()
                };
                if let Some(ui) = weak.upgrade() {
                    apply_focus_timer(&ui, &snapshot);
                }
                if !snapshot.running {
                    if snapshot.remaining_seconds == 0 {
                        notify_user("timer", &format!("{} timer finished", snapshot.mode));
                    }
                    if let Some(clock) = clock_weak.upgrade() {
                        clock.stop();
                    }
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_run_terminal(move |command| {
            let command = command.trim().to_string();
            if command.is_empty() {
                return;
            }
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let working_directory = PathBuf::from(ui.get_terminal_working_directory().to_string());
            let mut transcript = ui.get_terminal_output_text().to_string();
            if !transcript.is_empty() && !transcript.ends_with('\n') {
                transcript.push('\n');
            }
            transcript.push_str(&format!(
                "PS {}> {}\n",
                working_directory.display(),
                command
            ));
            ui.set_terminal_output_text(transcript.into());
            ui.set_terminal_status_text("Running".into());
            let weak = ui.as_weak();
            thread::spawn(move || {
                let (result, working_directory) =
                    execute_embedded_terminal_command(&command, &working_directory);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    let mut transcript = ui.get_terminal_output_text().to_string();
                    if !result.is_empty() {
                        if !transcript.ends_with('\n') {
                            transcript.push('\n');
                        }
                        transcript.push_str(&result);
                        transcript.push('\n');
                    }
                    if transcript.len() > 65_536 {
                        let discard = transcript.len() - 49_152;
                        let boundary = transcript[discard..]
                            .find('\n')
                            .map_or(discard, |offset| discard + offset + 1);
                        transcript.drain(..boundary);
                    }
                    ui.set_terminal_output_text(transcript.into());
                    ui.set_terminal_working_directory(working_directory.into());
                    ui.set_terminal_status_text("Ready".into());
                });
            });
        });
    }
    {
        let weak = ui.as_weak();
        let calendar_model = Rc::clone(&calendar_model);
        let calendar_open = Rc::clone(&calendar_open);
        ui.on_toggle_calendar(move || {
            let open = {
                let mut open = calendar_open.borrow_mut();
                *open = !*open;
                *open
            };
            if let Some(ui) = weak.upgrade() {
                if open { close_tool_panels(&ui); }
                ui.set_calendar_open(open);
                if open {
                    apply_calendar(&ui, &calendar_model.borrow());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        let calendar_model = Rc::clone(&calendar_model);
        ui.on_calendar_select_day(move |index| {
            calendar_model.borrow_mut().select_day(index as usize);
            if let Some(ui) = weak.upgrade() {
                apply_calendar(&ui, &calendar_model.borrow());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let calendar_model = Rc::clone(&calendar_model);
        ui.on_calendar_previous(move || {
            calendar_model.borrow_mut().shift_month(-1);
            if let Some(ui) = weak.upgrade() {
                apply_calendar(&ui, &calendar_model.borrow());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let calendar_model = Rc::clone(&calendar_model);
        ui.on_calendar_next(move || {
            calendar_model.borrow_mut().shift_month(1);
            if let Some(ui) = weak.upgrade() {
                apply_calendar(&ui, &calendar_model.borrow());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let calendar_model = Rc::clone(&calendar_model);
        ui.on_calendar_today(move || {
            calendar_model.borrow_mut().reset();
            if let Some(ui) = weak.upgrade() {
                apply_calendar(&ui, &calendar_model.borrow());
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        let note_store_for_close = Rc::clone(&notes_store);
        let note_path_for_close = notes_path.clone();
        let notes_dirty_for_close = Rc::clone(&notes_dirty);
        let notes_clock_for_close = Rc::clone(&notes_save_clock);
        ui.window().on_close_requested(move || {
            #[cfg(all(windows, feature = "ai-voice"))]
            if let Some(ui) = weak.upgrade() {
                ui.global::<VoiceDictation>().invoke_invalidate();
            }
            let _ = flush_pending_notes(
                &note_store_for_close,
                &note_path_for_close,
                &notes_dirty_for_close,
                &notes_clock_for_close,
            );
            if let Some(ui) = weak.upgrade() {
                let state = state.borrow();
                let selection = media_selection_state.borrow().clone();
                let geometry = current_window_geometry(&ui);
                *window_geometry_state.borrow_mut() = geometry;
                if let Some(writer) = settings_writer.as_ref() {
                    writer.submit(settings_snapshot(&state, &selection, geometry));
                }
                ui.set_dashboard_visible(false);
            }
            CloseRequestResponse::HideWindow
        });
    }
    #[cfg(all(windows, any(feature = "home-platform", feature = "ai-local", feature = "codex-live", feature = "copilot-live")))]
    let _clipboard_updates = {
        let weak = ui.as_weak();
        let history = Rc::clone(&clipboard_history);
        let selection = Rc::clone(&clipboard_selection);
        let query = Rc::clone(&clipboard_search_state);
        let status = Rc::clone(&clipboard_status);
        let capture_enabled = Rc::clone(&clipboard_capture_enabled);
        let baseline = Rc::clone(&clipboard_baseline);
        let refresh = Rc::new(move || {
            let Some(ui) = weak.upgrade() else {
                return Ok(());
            };
            #[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
            {
                let available = darkboard_poc::ai_attachments::clipboard_has_attachments();
                if available != ui.get_ai_clipboard_has_attachments() {
                    ui.set_ai_clipboard_has_attachments(available);
                }
            }
            let enabled = *capture_enabled.borrow();
            let Some(text) = baseline.borrow_mut().read_change(enabled, clipboard::read_text)? else {
                return Ok(());
            };
            let captured = history.borrow_mut().capture(text);
            if captured {
                *selection.borrow_mut() = None;
                ui.set_clipboard_selected_index(-1);
                let total = history.borrow().entries().len();
                *status.borrow_mut() = format!("Captured · {total} items · session memory only");
                apply_clipboard_state(
                    &ui,
                    &history.borrow(),
                    query.borrow().as_str(),
                    status.borrow().as_str(),
                    enabled,
                );
            }
            Ok::<(), ()>(())
        });
        let listener = clipboard::ClipboardListener::start({
            let refresh = Rc::clone(&refresh);
            let retry = Timer::default();
            move || {
                if refresh().is_ok() {
                    retry.stop();
                } else if !retry.running() {
                    let refresh = Rc::clone(&refresh);
                    retry.start(TimerMode::SingleShot, Duration::from_millis(100), move || {
                        let _ = refresh();
                    });
                }
            }
        });

        clipboard_baseline.borrow_mut().reset(initial_capture);
        #[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
        ui.set_ai_clipboard_has_attachments(darkboard_poc::ai_attachments::clipboard_has_attachments());

        match listener {
            Ok(listener) => (Some(listener), None),
            Err(error) => {
                warn!("could not subscribe to clipboard changes, using fallback: {error}");
                let timer = Timer::default();
                timer.start(TimerMode::Repeated, Duration::from_millis(700), move || {
                    let _ = refresh();
                });
                (None, Some(timer))
            }
        }
    };
    info!("Darkboard Rust POC · renderer={RENDERER_NAME}");

    let _home_timer = {
        let weak = ui.as_weak();
        let state = Rc::clone(&state);
        let attention_model = Rc::clone(&attention_model);
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(15), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let (summary, current) = {
                let current = state.borrow();
                let summary = evaluate_attention(
                    &mut attention_model.borrow_mut(),
                    &current,
                    weather::now_ms(),
                );
                (summary, current.clone())
            };
            apply_home_with_attention(&ui, &current, home_started, &summary);
        });
        timer
    };

    let _weather_timer = {
        #[cfg(all(feature = "weather-live", windows))]
        {
            use darkboard_poc::weather_live::WeatherWorker;

            let cache_path = weather_state.borrow().cache_path.clone();
            weather_state.borrow_mut().worker = Some(
                WeatherWorker::start(cache_path)
                    .map_err(|error| slint::PlatformError::Other(error.to_string()))?,
            );
            let weather_state = Rc::clone(&weather_state);
            ui.on_refresh_weather(move || {
                weather_state.borrow_mut().refresh.request_now(Instant::now());
            });
        }
        let weather_state = Rc::clone(&weather_state);
        let state = Rc::clone(&state);
        let weak = ui.as_weak();
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut weather = weather_state.borrow_mut();
            #[cfg(all(feature = "weather-live", windows))]
            while let Some(event) = weather.worker.as_ref().and_then(|worker| worker.try_recv()) {
                use darkboard_poc::weather_live::WeatherWorkerEvent;

                match event {
                    WeatherWorkerEvent::Snapshot(snapshot) => {
                        apply_weather_snapshot(&ui, &snapshot);
                        weather.snapshot = snapshot;
                    }
                    WeatherWorkerEvent::Locations(candidates) => {
                        apply_weather_search_results(&ui, &candidates);
                        weather.search_results = candidates;
                    }
                    WeatherWorkerEvent::SearchError { query, message } => {
                        ui.set_weather_search_status(
                            format!("Weather search · {query}: {message}").into(),
                        );
                    }
                    WeatherWorkerEvent::Error {
                        location,
                        message,
                        fallback,
                    } => {
                        warn!("weather fetch for {location} failed: {message}");
                        apply_weather_snapshot(&ui, &fallback);
                        weather.snapshot = fallback;
                    }
                }
            }
            let visible = ui.get_dashboard_visible()
                && matches!(state.borrow().selected_tab.as_str(), "Dashboard" | "Weather");
            if visible {
                let snapshot = &mut weather.snapshot;
                let previous = (snapshot.status, snapshot.age_minutes);
                snapshot.update_age(weather::now_ms(), weather::REFRESH_INTERVAL_MS);
                if previous != (snapshot.status, snapshot.age_minutes) {
                    apply_weather_status(&ui, snapshot);
                }
            }
            #[cfg(all(feature = "weather-live", windows))]
            {
                let WeatherUiState { worker, location, refresh, .. } = &mut *weather;
                if let (Some(worker), Some(location)) = (worker, location) {
                    refresh.refresh_if_due(Instant::now(), visible, || {
                        worker.request(location.clone())
                    });
                }
            }
        });
        timer
    };

    #[cfg(all(feature = "media-live", windows))]
    let _media_live = {
        let worker = Rc::new(
            darkboard_poc::media_live::MediaWorker::start()
                .map_err(|error| slint::PlatformError::Other(error.to_string()))?,
        );
        *media_worker_slot.borrow_mut() = Some(Rc::clone(&worker));
        let _ = worker.set_selection(media_selection_state.borrow().clone());
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_media_action(move |action| {
                let Some(action) = darkboard_poc::media_live::MediaAction::parse(action.as_str())
                else {
                    return;
                };
                if let Some(ui) = weak.upgrade() {
                    ui.set_media_status_text(
                        format!("Media · {} requested", action.label()).into(),
                    );
                }
                if let Err(error) = worker.request_action(action) {
                    warn!("media action request dropped: {error:?}");
                    if let Some(ui) = weak.upgrade() {
                        ui.set_media_status_text(
                            format!("Media · could not queue {}: {error:?}", action.label()).into(),
                        );
                    }
                }
            });
        }
        let worker_for_timer = Rc::clone(&worker);
        let media_history = Arc::clone(&media_history);
        let media_history_path = media_history_path.clone();
        let state = Rc::clone(&state);
        let weak = ui.as_weak();
        let mut media_artwork_cache = media_artwork_cache;
        let timer = Timer::default();
        let mut last_session_refresh = None;
        let mut last_audio_refresh = None;
        let mut was_showing_session = false;
        let mut was_showing_audio = false;
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            while let Some(event) = worker_for_timer.try_recv() {
                match event {
                    darkboard_poc::media_live::MediaWorkerEvent::Snapshot(snapshot) => {
                        let history_changed = snapshot.session.as_ref().is_some_and(|session| {
                            lock_media_history(&media_history).record(session, weather::now_ms())
                        });
                        if history_changed {
                            let history = lock_media_history(&media_history);
                            if let Err(error) = history.save_atomic(&media_history_path) {
                                warn!("media history save failed: {error}");
                            }
                            apply_media_history(&ui, &history);
                        }
                        apply_media_snapshot(&ui, &snapshot, &mut media_artwork_cache);
                    }
                    darkboard_poc::media_live::MediaWorkerEvent::Audio(snapshot) => {
                        apply_audio_snapshot(&ui, &snapshot);
                    }
                    darkboard_poc::media_live::MediaWorkerEvent::Error(message) => {
                        ui.set_media_status_text(format!("Media · {message}").into());
                    }
                }
            }
            let (session_consumer, media_selected) = {
                let state = state.borrow();
                (matches!(state.selected_tab.as_str(), "Media" | "Dashboard"), state.selected_tab == "Media")
            };
            let visible = ui.get_dashboard_visible();
            let showing_session = visible && session_consumer;
            let showing_audio = visible && media_selected;
            if showing_session && !was_showing_session {
                last_session_refresh = None;
            }
            if showing_audio && !was_showing_audio {
                last_audio_refresh = None;
            }
            was_showing_session = showing_session;
            was_showing_audio = showing_audio;

            let now = Instant::now();
            // Timeline updates are useful while visible. Hidden media history is event-driven,
            // with a watchdog for silent providers and the original cadence if registration fails.
            let interval = if showing_session || worker_for_timer.needs_refresh_fallback() {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(10)
            };
            if session_consumer
                && last_session_refresh.is_none_or(|last| now.duration_since(last) >= interval)
                && worker_for_timer.request_session_refresh().is_ok()
            {
                last_session_refresh = Some(now);
            }
            if showing_audio
                && last_audio_refresh.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
                && worker_for_timer.request_audio_refresh().is_ok()
            {
                last_audio_refresh = Some(now);
            }
        });
        (worker, timer)
    };

    #[cfg(all(feature = "lab-live", windows))]
    let _lab_live = {
        let worker = Rc::new(
            darkboard_poc::lab_live::LabWorker::start()
                .map_err(|error| slint::PlatformError::Other(error.to_string()))?,
        );
        let config_for_start = lab_config_state.borrow().clone();
        let pending_snapshot = darkboard_poc::lab::LabSnapshot::pending(&config_for_start.services);
        ui.set_lab_live_enabled(true);
        *lab_snapshot_state.borrow_mut() = Some(pending_snapshot.clone());
        apply_lab_snapshot(
            &ui,
            &pending_snapshot,
            &config_for_start,
        );
        if let Err(error) = worker.request(config_for_start.services.clone()) {
            ui.set_lab_action_feedback(format!("Could not start endpoint checks: {error:?}").into());
        } else {
            ui.set_lab_checking_service_id("*".into());
            ui.set_lab_action_feedback("Checking all configured endpoints…".into());
        }
        {
            let worker = Rc::clone(&worker);
            let config = Rc::clone(&lab_config_state);
            let last_snapshot = Rc::clone(&lab_snapshot_state);
            let weak = ui.as_weak();
            ui.on_refresh_lab(move || {
                if let Some(ui) = weak.upgrade()
                    && (ui.get_lab_config_transfer_busy() || ui.get_lab_editor_open() || ui.get_lab_settings_open())
                {
                    return;
                }
                let config = config.borrow().clone();
                match worker.request(config.services.clone()) {
                    Ok(()) => {
                        let pending = darkboard_poc::lab::LabSnapshot::pending(&config.services);
                        *last_snapshot.borrow_mut() = Some(pending.clone());
                        if let Some(ui) = weak.upgrade() {
                            ui.set_lab_checking_service_id("*".into());
                            ui.set_lab_action_feedback("Checking all configured endpoints…".into());
                            apply_lab_snapshot(&ui, &pending, &config);
                        }
                    }
                    Err(error) => {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_lab_action_feedback(
                                format!("A Home Lab check is already running: {error:?}").into(),
                            );
                        }
                    }
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let config = Rc::clone(&lab_config_state);
            let weak = ui.as_weak();
            ui.on_check_lab_service(move |service_id| {
                if let Some(ui) = weak.upgrade()
                    && (ui.get_lab_config_transfer_busy() || ui.get_lab_editor_open() || ui.get_lab_settings_open())
                {
                    return;
                }
                let config = config.borrow().clone();
                let Some(service) = config
                    .services
                    .iter()
                    .find(|service| service.id == service_id.as_str())
                else {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_lab_action_feedback("That service is no longer in the inventory.".into());
                    }
                    return;
                };
                match worker.request(vec![service.clone()]) {
                    Ok(()) => {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_lab_checking_service_id(service.id.clone().into());
                            ui.set_lab_action_feedback(format!("Checking {}…", service.name).into());
                        }
                    }
                    Err(error) => {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_lab_action_feedback(
                                format!("A Home Lab check is already running: {error:?}").into(),
                            );
                        }
                    }
                }
            });
        }
        let worker_for_timer = Rc::clone(&worker);
        let config_for_timer = Rc::clone(&lab_config_state);
        let last_snapshot = Rc::clone(&lab_snapshot_state);
        let state = Rc::clone(&state);
        let weak = ui.as_weak();
        let timer = Timer::default();
        let notify_user = Rc::clone(&notify_user);
        let mut lab_transitions = darkboard_poc::notification_sound::StateTransitions::<String, lab::LabStatus>::default();
        let mut lab_provider_failed = false;
        let initial_interval = Duration::from_millis(
            config_for_timer.borrow().interval_ms.clamp(15_000, 600_000),
        );
        let mut next_refresh = Instant::now() + initial_interval;
        timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            while let Some(event) = worker_for_timer.try_recv() {
                match event {
                    darkboard_poc::lab_live::LabWorkerEvent::Snapshot(snapshot) => {
                        let config = config_for_timer.borrow().clone();
                        let check_id = ui.get_lab_checking_service_id().to_string();
                        let feedback = if check_id == "*" {
                            "All configured endpoint checks completed".to_string()
                        } else if let Some(result) = snapshot.services.first() {
                            format!("{} · {} · {}", result.service.name, result.status.label(), result.latency_ms.map_or_else(|| "no latency".to_string(), |ms| format!("{ms} ms")))
                        } else {
                            "Home Lab inventory updated".to_string()
                        };
                        let mut update = snapshot;
                        if check_id != "" && check_id != "*"
                            && let Some(result) = update.services.first()
                        {
                            update.checked_at = format!("{} checked just now", result.service.name);
                        }
                        let previous = last_snapshot.borrow().clone();
                        let merged = darkboard_poc::lab::LabSnapshot::merge_update(
                            previous.as_ref(),
                            update,
                            &config.services,
                        );
                        lab_provider_failed = false;
                        let mut changed_services = Vec::new();
                        for service in &merged.services {
                            let state = match service.status {
                                lab::LabStatus::Online | lab::LabStatus::Offline | lab::LabStatus::Degraded => Some(service.status),
                                _ => None,
                            };
                            if let Some((previous, current)) = lab_transitions
                                .observe(service.service.id.clone(), state)
                            {
                                changed_services.push(format!(
                                    "{}: {} → {}",
                                    service.service.name,
                                    previous.label(),
                                    current.label(),
                                ));
                            }
                        }
                        lab_transitions.retain(|id, _| config.services.iter().any(|s| &s.id == id));
                        if !changed_services.is_empty() {
                            let detail = if changed_services.len() <= 2 {
                                format!("Home Lab · {}", changed_services.join(" · "))
                            } else {
                                format!(
                                    "Home Lab · {} · +{} services changed",
                                    changed_services[..2].join(" · "),
                                    changed_services.len() - 2,
                                )
                            };
                            notify_user("home-lab", &detail);
                        }
                        *last_snapshot.borrow_mut() = Some(merged.clone());
                        ui.set_lab_checking_service_id("".into());
                        ui.set_lab_action_feedback(feedback.into());
                        apply_lab_snapshot(&ui, &merged, &config);
                    }
                    darkboard_poc::lab_live::LabWorkerEvent::Error(message) => {
                        if !lab_provider_failed {
                            notify_user("home-lab", "Home Lab check failed · open Home Lab for details");
                        }
                        lab_provider_failed = true;
                        ui.set_lab_checking_service_id("".into());
                        ui.set_lab_action_feedback(format!("Home Lab check failed: {message}").into());
                        ui.set_lab_status_text(
                            format!("Home Lab · provider error: {message}").into(),
                        );
                    }
                }
            }
            let now = Instant::now();
            if state.borrow().selected_tab == "Home Lab" && now >= next_refresh {
                let config = config_for_timer.borrow().clone();
                let interval = Duration::from_millis(config.interval_ms.clamp(15_000, 600_000));
                // Bind first: edition 2024 keeps the `borrow()` temporary alive for the whole
                // `if let` body, and the body below re-borrows `last_snapshot` mutably.
                let snapshot = last_snapshot.borrow().clone();
                if let Some(snapshot) = snapshot {
                    let stale = snapshot.stale_if_older(
                        weather::now_ms(),
                        interval.as_millis().saturating_mul(2) as u64,
                    );
                    if stale != snapshot {
                        *last_snapshot.borrow_mut() = Some(stale.clone());
                        apply_lab_snapshot(&ui, &stale, &config);
                    }
                }
                if ui.get_lab_config_transfer_busy()
                    || ui.get_lab_editor_open()
                    || ui.get_lab_settings_open()
                    || !ui.get_lab_checking_service_id().is_empty()
                {
                    next_refresh = now + interval;
                } else if worker_for_timer.request(config.services.clone()).is_ok() {
                    next_refresh = now + interval;
                    ui.set_lab_checking_service_id("*".into());
                    ui.set_lab_action_feedback("Checking all configured endpoints…".into());
                } else {
                    next_refresh = now + interval;
                }
            }
        });
        (worker, timer)
    };

    #[cfg(all(
        any(
            feature = "telemetry-live",
            feature = "process-live",
            feature = "io-live",
            feature = "shell-live",
            feature = "codex-live"
        ),
        windows
    ))]
    let native_window_handle = native_window::native_handle(ui.window());

    #[cfg(all(
        any(
            feature = "telemetry-live",
            feature = "process-live",
            feature = "io-live",
            feature = "shell-live",
            feature = "codex-live"
        ),
        windows
    ))]
    if let Some(handle) = native_window_handle {
        let _ = native_window::clamp_to_work_area(handle);
        native_window::prepare_dashboard_window(handle);
        *window_geometry_state.borrow_mut() = current_window_geometry(&ui);
    }

    #[cfg(all(feature = "drive-live", windows))]
    let _drive_live = {
        let worker = Rc::new(
            darkboard_poc::drive_sampler::DriveWorker::start()
                .map_err(|error| slint::PlatformError::Other(error.to_string()))?,
        );
        let worker_for_timer = Rc::clone(&worker);
        let state = Rc::clone(&state);
        let weak = ui.as_weak();
        let timer = Timer::default();
        let mut next_poll = Instant::now();
        timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let now = Instant::now();
            let visible = ui.get_dashboard_visible();
            while let Some(event) = worker_for_timer.try_recv() {
                match event {
                    darkboard_poc::drive_sampler::DriveWorkerEvent::Snapshot(drives) => {
                        apply_drive_rows(&ui, &drives);
                    }
                    darkboard_poc::drive_sampler::DriveWorkerEvent::Error(message) => {
                        ui.set_drive_status_text(
                            format!("Drive telemetry · provider error: {message}").into(),
                        );
                    }
                }
            }
            if visible
                && state.borrow().selected_tab == "Performance"
                && now >= next_poll
                && worker_for_timer.request_poll().is_ok()
            {
                next_poll = now + Duration::from_secs(10);
            }
        });
        (worker, timer)
    };

    {
        let weak = ui.as_weak();
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let launcher_shortcuts_state = Rc::clone(&launcher_shortcuts_state);
        let lab_config_state = Rc::clone(&lab_config_state);
        let notes_store = Rc::clone(&notes_store);
        let settings_writer = settings_writer.clone();
        ui.on_tab_changed(move |tab| {
            info!("tab -> {tab}");
            let (selected_tab, settings_snapshot) = {
                let mut state = state.borrow_mut();
                state.apply(state::AppEvent::TabSelected(tab.to_string()));
                (
                    state.selected_tab.clone(),
                    settings_snapshot(
                        &state,
                        &media_selection_state.borrow(),
                        *window_geometry_state.borrow(),
                    ),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_selected_tab(selected_tab.clone().into());
                match selected_tab.as_str() {
                    "AI" => {
                        match ui.get_ai_attention_provider().as_str() {
                            "codex" => {
                                ui.set_ai_provider_local(false);
                                ui.set_ai_provider_copilot(false);
                            }
                            "copilot" => {
                                ui.set_ai_provider_local(false);
                                ui.set_ai_provider_copilot(true);
                            }
                            "local" => {
                                ui.set_ai_provider_local(true);
                                ui.set_ai_provider_copilot(false);
                            }
                            _ => {}
                        }
                        if !ui.get_codex_approval_pending() {
                            ui.set_ai_attention(false);
                            ui.set_ai_attention_text("".into());
                            ui.set_ai_attention_provider("".into());
                        }
                    }
                    "Performance" => {
                        ui.set_system_alert_attention(false);
                        ui.set_system_alert_attention_text("".into());
                    }
                    "Home Lab" => {
                        ui.set_home_lab_attention(false);
                        ui.set_home_lab_attention_text("".into());
                    }
                    _ => {}
                }
                if selected_tab == "Home Lab" {
                    ui.set_lab_service_scroll_y(0.0);
                }
                if selected_tab == "Utilities" {
                    let query = ui.get_utility_search().to_string();
                    apply_utility_rows(
                        &ui,
                        &query,
                        &launcher_shortcuts_state.borrow(),
                        &lab_config_state.borrow(),
                        &notes_store.borrow(),
                    );
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_overview_search(move |query| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let browser = ui.get_search_browser().to_string();
            let template = ui.get_search_url().to_string();
            match utilities::open_search(query.as_str(), &browser, &template) {
                Ok(_) => {
                    ui.set_home_search_status("".into());
                    minimize_dashboard(&ui);
                }
                Err(error) => ui.set_home_search_status(error.into()),
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_minimize_requested(move || {
            if let Some(ui) = weak.upgrade() {
                minimize_dashboard(&ui);
            }
        });
    }

    #[cfg(feature = "codex-live")]
    let _codex_live = {
        let worker = Rc::new(
            darkboard_poc::codex_live::CodexWorker::start_with_history_and_preferences(
                settings::settings_path().with_file_name("codex-history.json"),
                codex_preferences_state.borrow().clone(),
            )
            .map_err(|error| slint::PlatformError::Other(error.to_string()))?,
        );
        *codex_worker_slot.borrow_mut() = Some(Rc::clone(&worker));

        let history = Rc::new(RefCell::new(CodexHistoryView::default()));
        let messages = Rc::new(slint::VecModel::<AiMessageRow>::default());
        ui.set_codex_messages(slint::ModelRc::from(Rc::clone(&messages)));
        {
            let view = Rc::clone(&history);
            let weak = ui.as_weak();
            ui.on_codex_history_filter(move || {
                if let Some(ui) = weak.upgrade() {
                    view.borrow().publish(&ui);
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_codex_select_chat(move |id| {
                if let Err(error) = worker.request_select_chat(id.to_string())
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_codex_status_text(format!("Codex · could not open chat: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_codex_remove_chat(move |id| {
                if let Err(error) = worker.request_remove_chat(id.to_string())
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_codex_status_text(format!("Codex · could not remove chat: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_codex_connect(move || {
                if let Err(error) = worker.request_connect()
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_codex_status_text(
                        format!("Codex · connect request dropped: {error:?}").into(),
                    );
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_codex_sign_in(move || {
                if let Err(error) = worker.request_login()
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_codex_status_text(
                        format!("Codex · sign-in request dropped: {error:?}").into(),
                    );
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            let attachment_store = std::sync::Arc::clone(&ai_attachment_store);
            ui.on_codex_send(move |text| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let mode = if ui.get_codex_task_mode() {
                    darkboard_poc::codex::CodexMode::Task
                } else {
                    darkboard_poc::codex::CodexMode::Ask
                };
                let workspace_text = ui.get_codex_workspace_text();
                let workspace_text = workspace_text.trim();
                let workspace = if workspace_text.is_empty() {
                    std::env::current_dir().unwrap_or_default()
                } else {
                    std::path::PathBuf::from(workspace_text)
                };
                let reasoning = ui.get_codex_reasoning_text();
                let attachments = attachment_store.lock().map(|items| items.clone()).unwrap_or_default();
                match worker.request_prompt_with_attachments(text.as_str(), mode, workspace, reasoning.as_str(), &attachments) {
                    Ok(()) => {}
                    Err(error) => ui.set_codex_status_text(
                        format!("Codex · prompt request dropped: {error:?}").into(),
                    ),
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            ui.on_codex_new_chat(move || {
                let _ = worker.request_new_chat();
            });
        }
        {
            let worker = Rc::clone(&worker);
            ui.on_codex_stop(move || {
                let _ = worker.request_stop();
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            let preferences = Rc::clone(&codex_preferences_state);
            let preferences_path = codex_preferences_path.clone();
            ui.on_codex_model(move |model| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = worker.request_model(model.as_str()) {
                    ui.set_codex_status_text(
                        format!("Codex · model request dropped: {error:?}").into(),
                    );
                    return;
                }
                let result = {
                    let mut preferences = preferences.borrow_mut();
                    preferences.set_model(model.as_str());
                    preferences.save(&preferences_path)
                };
                if let Err(error) = result {
                    ui.set_codex_status_text(
                        format!("Codex · could not save model preference: {error}").into(),
                    );
                }
            });
        }
        {
            let weak = ui.as_weak();
            let preferences = Rc::clone(&codex_preferences_state);
            let preferences_path = codex_preferences_path.clone();
            ui.on_codex_reasoning_changed(move |reasoning| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let result = {
                    let mut preferences = preferences.borrow_mut();
                    preferences.set_reasoning(reasoning.as_str());
                    preferences.save(&preferences_path)
                };
                if let Err(error) = result {
                    ui.set_codex_status_text(
                        format!("Codex · could not save reasoning preference: {error}").into(),
                    );
                }
            });
        }
        {
            let weak = ui.as_weak();
            ui.on_codex_choose_workspace(move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if ui.get_codex_workspace_picker_open() {
                    return;
                }
                ui.set_codex_workspace_picker_open(true);
                let weak = ui.as_weak();
                let spawn = thread::Builder::new()
                    .name("codex-workspace-picker".into())
                    .spawn(move || {
                        let result = workspace_picker::choose_workspace();
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            ui.set_codex_workspace_picker_open(false);
                            match result {
                                Ok(Some(path)) => {
                                    ui.set_codex_workspace_text(path.to_string_lossy().into_owned().into());
                                    ui.set_codex_status_text("Codex · workspace selected".into());
                                }
                                Ok(None) => {}
                                Err(error) => ui.set_codex_status_text(format!("Codex · {error}").into()),
                            }
                        });
                    });
                if let Err(error) = spawn {
                    ui.set_codex_workspace_picker_open(false);
                    ui.set_codex_status_text(format!("Codex · could not open folder picker: {error}").into());
                }
            });
        }
        {
            let weak = ui.as_weak();
            ui.on_codex_copy_message(move |message| {
                if let Some(ui) = weak.upgrade() {
                    ai_copy::copy(&ui, ai_copy::Provider::Codex, message);
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_codex_approval(move |accept| {
                if worker.request_approval(accept).is_ok()
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_codex_approval_pending(false);
                    ui.set_ai_attention(false);
                    ui.set_ai_attention_text("".into());
                    ui.set_ai_attention_provider("".into());
                }
            });
        }
        {
            let weak = ui.as_weak();
            ui.on_codex_mode_changed(move |task| {
                if let Some(ui) = weak.upgrade() {
                    ui.set_codex_status_text(
                        if task {
                            "Codex · task mode · workspace-write"
                        } else {
                            "Codex · ask mode · read-only"
                        }
                        .into(),
                    );
                }
            });
        }
        let weak = ui.as_weak();
        let worker_for_events = Rc::clone(&worker);
        let preferences_for_events = Rc::clone(&codex_preferences_state);
        let notify_user = Rc::clone(&notify_user);
        let attachment_store_for_events = std::sync::Arc::clone(&ai_attachment_store);
        ui.on_codex_events_ready(move || {
            let Some(ui) = weak.upgrade() else {
                worker_for_events.finish_event_wakeup();
                return;
            };
            for _ in 0..64 {
                let Some(event) = worker_for_events.try_recv() else {
                    break;
                };
                match event {
                    darkboard_poc::codex_live::CodexWorkerEvent::Status(status) => {
                        ui.set_codex_status_text(status.into());
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::History { entries, selected } => {
                        let mut history = history.borrow_mut();
                        history.entries = entries;
                        history.selected = selected;
                        history.publish(&ui);
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Transcript(transcript) => {
                        let matches = |row: &AiMessageRow, message: &darkboard_poc::codex_live::CodexChatMessage| {
                            row.user == message.user && row.body.as_str() == message.body
                        };
                        if messages.row_count() == transcript.len() {
                            for (index, message) in transcript.into_iter().enumerate() {
                                if !messages.row_data(index).is_some_and(|row| matches(&row, &message)) {
                                    messages.set_row_data(index, ai_message_row(message.user, message.body));
                                }
                            }
                        } else {
                            let rows: Vec<_> = transcript.into_iter().enumerate().map(|(index, message)| {
                                messages.row_data(index).filter(|row| matches(row, &message))
                                    .unwrap_or_else(|| ai_message_row(message.user, message.body))
                            }).collect();
                            messages.set_vec(rows);
                        }
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Busy(busy) => {
                        ui.set_codex_busy(busy);
                        if !busy && ui.get_codex_approval_pending() {
                            ui.set_codex_approval_pending(false);
                            if ui.get_ai_attention_provider() == "codex" {
                                ui.set_ai_attention(false);
                                ui.set_ai_attention_text("".into());
                                ui.set_ai_attention_provider("".into());
                            }
                        }
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Connected(connected) => {
                        ui.set_codex_connected(connected);
                        if !connected {
                            ui.set_codex_models(weather_string_model(vec![]));
                            ui.set_codex_reasoning_options(weather_string_model(vec!["default".into()]));
                        }
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Models(models) => {
                        ui.set_codex_models(weather_string_model(models));
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Model(model) => {
                        ui.set_codex_model_text(model.into());
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::LoginUrl(url) => {
                        let status = match utilities::open_external_url(&url) {
                            Ok(message) => format!("Codex · {message}"),
                            Err(error) => format!("Codex · sign-in link not opened: {error}"),
                        };
                        ui.set_codex_status_text(status.into());
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::ReasoningOptions {
                        options,
                        default,
                    } => {
                        let hint = if options.is_empty() {
                            "Provider default reasoning".to_string()
                        } else {
                            format!(
                                "Provider options: {} · default {}",
                                options.join(", "),
                                default.as_deref().unwrap_or("provider default")
                            )
                        };
                        let preferred = preferences_for_events.borrow().reasoning.clone();
                        let selected = if preferred != "default"
                            && options.iter().any(|option| option == &preferred)
                        {
                            preferred
                        } else {
                            "default".to_string()
                        };
                        ui.set_codex_reasoning_text(selected.into());
                        let mut choices = vec!["default".to_string()];
                        choices.extend(options);
                        ui.set_codex_reasoning_options(weather_string_model(choices));
                        ui.set_codex_reasoning_hint_text(hint.into());
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Approval { detail, .. } => {
                        notify_user("ai-approval", "Codex approval needed");
                        ui.set_codex_approval_text(detail.into());
                        ui.set_codex_approval_pending(true);
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::TurnCompleted => {
                        notify_user("ai-codex-completion", "Codex reply ready");
                        ui.set_prompt_text("".into());
                        if let Ok(mut current) = attachment_store_for_events.lock() {
                            current.clear();
                        }
                        ui.set_ai_attachment_text("".into());
                        ui.set_ai_attachment_preview("".into());
                        ui.set_ai_context_preview_open(false);
                    }
                    darkboard_poc::codex_live::CodexWorkerEvent::Error(error) => {
                        notify_user("ai-codex-error", "Codex error · open AI for details");
                        ui.set_codex_approval_pending(false);
                        ui.set_codex_status_text(format!("Codex · error: {error}").into());
                    }
                }
            }
            worker_for_events.finish_event_wakeup();
        });
        {
            let weak = ui.as_weak();
            worker.set_event_notifier(move || {
                weak.upgrade_in_event_loop(|ui| ui.invoke_codex_events_ready())
                    .is_ok()
            });
        }
        if let Err(error) = worker.request_connect() {
            ui.set_codex_status_text(
                format!("Codex · automatic reconnect request failed: {error:?}").into(),
            );
        }
        worker
    };

    #[cfg(feature = "copilot-live")]
    let _copilot_live = {
        let worker = Rc::new(
            darkboard_poc::copilot_live::CopilotWorker::start_with_history(
                settings::settings_path().with_file_name("copilot-history.json"),
                copilot_preferences_state.borrow().clone(),
            )
            .map_err(|error| slint::PlatformError::Other(error.to_string()))?,
        );
        *copilot_worker_slot.borrow_mut() = Some(Rc::clone(&worker));

        let history = Rc::new(RefCell::new(CopilotHistoryView::default()));
        let messages = Rc::new(slint::VecModel::<AiMessageRow>::default());
        ui.set_copilot_messages(slint::ModelRc::from(Rc::clone(&messages)));
        {
            let view = Rc::clone(&history);
            let weak = ui.as_weak();
            ui.on_copilot_history_filter(move || {
                if let Some(ui) = weak.upgrade() {
                    view.borrow().publish(&ui);
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_copilot_select_chat(move |id| {
                if let Err(error) = worker.request_select_chat(id.to_string())
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_copilot_status_text(format!("Copilot · could not open chat: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_copilot_remove_chat(move |id| {
                if let Err(error) = worker.request_remove_chat(id.to_string())
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_copilot_status_text(format!("Copilot · could not remove chat: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_copilot_connect(move || {
                if let Err(error) = worker.request_connect()
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_copilot_status_text(format!("Copilot · connect request dropped: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            ui.on_copilot_sign_in(move || {
                if let Err(error) = worker.request_login()
                    && let Some(ui) = weak.upgrade()
                {
                    ui.set_copilot_status_text(format!("Copilot · sign-in request dropped: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            let attachment_store = std::sync::Arc::clone(&ai_attachment_store);
            ui.on_copilot_send(move |text| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let workspace_text = ui.get_copilot_workspace_text();
                let workspace = if workspace_text.trim().is_empty() {
                    std::env::current_dir().unwrap_or_default()
                } else {
                    PathBuf::from(workspace_text.trim())
                };
                let attachments = attachment_store.lock().map(|items| items.clone()).unwrap_or_default();
                if let Err(error) = worker.request_prompt_with_attachments(text.as_str(), workspace, &attachments) {
                    ui.set_copilot_status_text(format!("Copilot · prompt request dropped: {error:?}").into());
                }
            });
        }
        {
            let worker = Rc::clone(&worker);
            ui.on_copilot_new_chat(move || {
                let _ = worker.request_new_chat();
            });
        }
        {
            let worker = Rc::clone(&worker);
            ui.on_copilot_stop(move || {
                let _ = worker.request_stop();
            });
        }
        {
            let worker = Rc::clone(&worker);
            let weak = ui.as_weak();
            let preferences = Rc::clone(&copilot_preferences_state);
            let preferences_path = copilot_preferences_path.clone();
            ui.on_copilot_model(move |model| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = worker.request_model(model.as_str()) {
                    ui.set_copilot_status_text(format!("Copilot · model request dropped: {error:?}").into());
                    return;
                }
                let result = {
                    let mut preferences = preferences.borrow_mut();
                    preferences.set_model(model.as_str());
                    preferences.set_workspace(ui.get_copilot_workspace_text().as_str());
                    preferences.save(&preferences_path)
                };
                if let Err(error) = result {
                    ui.set_copilot_status_text(format!("Copilot · could not save preference: {error}").into());
                }
            });
        }
        {
            let weak = ui.as_weak();
            ui.on_copilot_choose_workspace(move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                if ui.get_copilot_workspace_picker_open() {
                    return;
                }
                ui.set_copilot_workspace_picker_open(true);
                let weak = ui.as_weak();
                let spawn = thread::Builder::new()
                    .name("copilot-workspace-picker".into())
                    .spawn(move || {
                        let result = workspace_picker::choose_workspace();
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            ui.set_copilot_workspace_picker_open(false);
                            match result {
                                Ok(Some(path)) => {
                                    let text = path.to_string_lossy().into_owned();
                                    ui.set_copilot_workspace_text(text.clone().into());
                                    ui.set_copilot_status_text("Copilot · workspace selected · save settings to persist".into());
                                }
                                Ok(None) => {}
                                Err(error) => ui.set_copilot_status_text(format!("Copilot · {error}").into()),
                            }
                        });
                    });
                if let Err(error) = spawn {
                    ui.set_copilot_workspace_picker_open(false);
                    ui.set_copilot_status_text(format!("Copilot · could not open folder picker: {error}").into());
                }
            });
        }
        {
            let weak = ui.as_weak();
            ui.on_copilot_copy_message(move |message| {
                if let Some(ui) = weak.upgrade() {
                    ai_copy::copy(&ui, ai_copy::Provider::Copilot, message);
                }
            });
        }
        let weak = ui.as_weak();
        let worker_for_events = Rc::clone(&worker);
        let notify_user = Rc::clone(&notify_user);
        let attachment_store_for_events = std::sync::Arc::clone(&ai_attachment_store);
        ui.on_copilot_events_ready(move || {
            let Some(ui) = weak.upgrade() else {
                worker_for_events.finish_event_wakeup();
                return;
            };
            for _ in 0..64 {
                let Some(event) = worker_for_events.try_recv() else {
                    break;
                };
                match event {
                    darkboard_poc::copilot_live::CopilotWorkerEvent::Status(status) => {
                        ui.set_copilot_status_text(status.into());
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::History { entries, selected } => {
                        let mut history = history.borrow_mut();
                        history.entries = entries;
                        history.selected = selected;
                        history.publish(&ui);
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::Transcript(transcript) => {
                        let matches = |row: &AiMessageRow, message: &darkboard_poc::copilot_live::CopilotChatMessage| {
                            row.user == message.user && row.body.as_str() == message.body
                        };
                        if messages.row_count() == transcript.len() {
                            for (index, message) in transcript.into_iter().enumerate() {
                                if !messages.row_data(index).is_some_and(|row| matches(&row, &message)) {
                                    messages.set_row_data(index, ai_message_row(message.user, message.body));
                                }
                            }
                        } else {
                            let rows: Vec<_> = transcript.into_iter().enumerate().map(|(index, message)| {
                                messages.row_data(index).filter(|row| matches(row, &message))
                                    .unwrap_or_else(|| ai_message_row(message.user, message.body))
                            }).collect();
                            messages.set_vec(rows);
                        }
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::Busy(busy) => {
                        ui.set_copilot_busy(busy);
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::Connected(connected) => {
                        ui.set_copilot_connected(connected);
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::Model(model) => {
                        ui.set_copilot_model_text(model.into());
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::TurnCompleted => {
                        notify_user("ai-copilot-completion", "Copilot reply ready");
                        ui.set_prompt_text("".into());
                        if let Ok(mut current) = attachment_store_for_events.lock() {
                            current.clear();
                        }
                        ui.set_ai_attachment_text("".into());
                        ui.set_ai_attachment_preview("".into());
                        ui.set_ai_context_preview_open(false);
                    }
                    darkboard_poc::copilot_live::CopilotWorkerEvent::Error(error) => {
                        notify_user("ai-copilot-error", "Copilot error · open AI for details");
                        ui.set_copilot_status_text(format!("Copilot · error: {error}").into());
                    }
                }
            }
            worker_for_events.finish_event_wakeup();
        });
        {
            let weak = ui.as_weak();
            worker.set_event_notifier(move || {
                weak.upgrade_in_event_loop(|ui| ui.invoke_copilot_events_ready())
                    .is_ok()
            });
        }
        if let Err(error) = worker.request_connect() {
            ui.set_copilot_status_text(format!("Copilot · automatic connect request failed: {error:?}").into());
        }
        worker
    };

    #[cfg(not(feature = "copilot-live"))]
    {
        let weak = ui.as_weak();
        ui.on_copilot_connect(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_copilot_status_text(
                    "Copilot · provider not enabled · build with --features copilot-live".into(),
                );
            }
        });
        let weak = ui.as_weak();
        ui.on_copilot_sign_in(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_copilot_status_text(
                    "Copilot · provider not enabled · build with --features copilot-live".into(),
                );
            }
        });
        let weak = ui.as_weak();
        ui.on_copilot_send(move |_text| {
            if let Some(ui) = weak.upgrade() {
                ui.set_copilot_status_text(
                    "Copilot · provider not enabled · build with --features copilot-live".into(),
                );
            }
        });
        ui.on_copilot_history_filter(|| {});
        ui.on_copilot_select_chat(|_| {});
        ui.on_copilot_remove_chat(|_| {});
        ui.on_copilot_new_chat(|| {});
        ui.on_copilot_stop(|| {});
        ui.on_copilot_model(|_| {});
        ui.on_copilot_choose_workspace(|| {});
        ui.on_copilot_copy_message(|_| {});
    }

    #[cfg(not(feature = "codex-live"))]
    {
        let weak = ui.as_weak();
        ui.on_codex_connect(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_codex_status_text(
                    "Codex · provider not enabled · build with --features codex-live".into(),
                );
            }
        });
        let weak = ui.as_weak();
        ui.on_codex_sign_in(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_codex_status_text(
                    "Codex · provider not enabled · build with --features codex-live".into(),
                );
            }
        });
        let weak = ui.as_weak();
        ui.on_codex_send(move |_text| {
            if let Some(ui) = weak.upgrade() {
                ui.set_codex_status_text(
                    "Codex · provider not enabled · build with --features codex-live".into(),
                );
            }
        });
        ui.on_codex_history_filter(|| {});
        ui.on_codex_select_chat(|_| {});
        ui.on_codex_remove_chat(|_| {});
        ui.on_codex_new_chat(|| {});
        ui.on_codex_stop(|| {});
        ui.on_codex_approval(|_| {});
        ui.on_codex_model(|_| {});
        ui.on_codex_reasoning_changed(|_| {});
        ui.on_codex_choose_workspace(|| {});
        ui.on_codex_copy_message(|_| {});
        ui.on_codex_mode_changed(|_| {});
    }

    {
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_text_size_changed(move |larger| {
            let settings_snapshot = {
                let mut state = state.borrow_mut();
                state.apply(state::AppEvent::TextSizeChanged(larger));
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
            info!(
                "text preset: {}",
                if larger { "larger" } else { "comfortable" }
            );
        });
    }

    {
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_theme_changed(move |light| {
            let settings_snapshot = {
                let mut state = state.borrow_mut();
                state.apply(state::AppEvent::ThemeChanged(light));
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_accent_theme_changed(move |accent| {
            let accent = accent.to_string();
            let settings_snapshot = {
                let mut state = state.borrow_mut();
                state.apply(state::AppEvent::AccentThemeChanged(accent));
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_remember_last_tab_changed(move |remember| {
            let settings_snapshot = {
                let mut state = state.borrow_mut();
                state.apply(state::AppEvent::RememberLastTabChanged(remember));
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
        });
    }

    {
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_temperature_limits_changed(move |cpu, gpu| {
            let settings_snapshot = {
                let mut state = state.borrow_mut();
                state.apply(state::AppEvent::TemperatureLimitsChanged { cpu, gpu });
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(settings_snapshot);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_search_browser_changed(move |browser| {
            let browser = settings::sanitize_search_browser(browser.as_str()).to_string();
            let snapshot = {
                let mut state = state.borrow_mut();
                state.search_browser = browser;
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(snapshot);
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_search_settings_status("".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        ui.on_search_url_changed(move |value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let raw = value.to_string();
            let trimmed = raw.trim();
            let valid = trimmed.is_empty() || settings::search_url_is_valid(trimmed);
            let url = settings::sanitize_search_url(trimmed);
            let snapshot = {
                let mut state = state.borrow_mut();
                state.search_url = url.clone();
                settings_snapshot(
                    &state,
                    &media_selection_state.borrow(),
                    *window_geometry_state.borrow(),
                )
            };
            ui.set_search_url(url.clone().into());
            ui.set_search_settings_status(
                if valid {
                    "Search settings saved".into()
                } else {
                    "Invalid search URL; restored the default template".into()
                },
            );
            if let Some(writer) = settings_writer.as_ref() {
                writer.submit(snapshot);
            }
        });
    }

    {
        let weak = ui.as_weak();
        let transfer_available = settings_transfer_available;
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        ui.on_settings_export_requested(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !transfer_available {
                ui.set_settings_transfer_status("Settings export is unavailable in this build.".into());
                return;
            }
            if ui.get_settings_transfer_busy() || ui.get_settings_import_pending() {
                return;
            }
            let snapshot = settings_snapshot(
                &state.borrow(),
                &media_selection_state.borrow(),
                current_window_geometry(&ui),
            );
            ui.set_settings_transfer_busy(true);
            ui.set_settings_transfer_status("Choose where to export Darkboard preferences.".into());
            let weak = ui.as_weak();
            let spawn = thread::Builder::new()
                .name("darkboard-settings-export".into())
                .spawn(move || {
                    let result = settings_file_picker::choose_settings_file(
                        settings_file_picker::SettingsFileAction::Export,
                    )
                    .and_then(|choice| match choice {
                        Some(path) => settings::save_atomic(&path, &snapshot)
                            .map(|()| Some(path))
                            .map_err(|error| format!("Could not export preferences: {error}")),
                        None => Ok(None),
                    });
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_settings_transfer_busy(false);
                        match result {
                            Ok(Some(path)) => {
                                let name = path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "file".into());
                                ui.set_settings_transfer_status(
                                    format!("Exported {name}.").into(),
                                );
                            }
                            Ok(None) => {
                                ui.set_settings_transfer_status("Export cancelled.".into());
                            }
                            Err(error) => {
                                ui.set_settings_transfer_status(error.into());
                            }
                        }
                    });
                });
            if let Err(error) = spawn {
                ui.set_settings_transfer_busy(false);
                ui.set_settings_transfer_status(
                    format!("Could not open export dialog: {error}").into(),
                );
            }
        });
    }

    {
        let weak = ui.as_weak();
        let transfer_available = settings_transfer_available;
        let pending_settings_import = std::sync::Arc::clone(&pending_settings_import);
        ui.on_settings_import_requested(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !transfer_available {
                ui.set_settings_transfer_status("Settings import is unavailable in this build.".into());
                return;
            }
            if ui.get_settings_transfer_busy() || ui.get_settings_import_pending() {
                return;
            }
            ui.set_settings_transfer_busy(true);
            ui.set_settings_transfer_status("Select a Darkboard preferences JSON file.".into());
            let weak = ui.as_weak();
            let pending_settings_import = std::sync::Arc::clone(&pending_settings_import);
            let spawn = thread::Builder::new()
                .name("darkboard-settings-import-picker".into())
                .spawn(move || {
                    let result = settings_file_picker::choose_settings_file(
                        settings_file_picker::SettingsFileAction::Import,
                    )
                    .and_then(|choice| match choice {
                        Some(path) => settings::import_from(&path).map(Some),
                        None => Ok(None),
                    });
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_settings_transfer_busy(false);
                        match result {
                            Ok(Some(settings)) => {
                                let preview = settings_import_summary(&settings);
                                *pending_settings_import.lock().expect("pending settings import mutex poisoned") = Some(settings);
                                ui.set_settings_import_preview(preview.into());
                                ui.set_settings_transfer_status(
                                    "File validated. Review the import before applying.".into(),
                                );
                                ui.set_settings_import_pending(true);
                            }
                            Ok(None) => {
                                ui.set_settings_transfer_status("Import cancelled.".into());
                            }
                            Err(error) => {
                                ui.set_settings_transfer_status(error.into());
                            }
                        }
                    });
                });
            if let Err(error) = spawn {
                ui.set_settings_transfer_busy(false);
                ui.set_settings_transfer_status(
                    format!("Could not open import dialog: {error}").into(),
                );
            }
        });
    }

    {
        let weak = ui.as_weak();
        let pending_settings_import = std::sync::Arc::clone(&pending_settings_import);
        ui.on_settings_import_cancelled(move || {
            pending_settings_import.lock().expect("pending settings import mutex poisoned").take();
            if let Some(ui) = weak.upgrade() {
                ui.set_settings_import_pending(false);
                ui.set_settings_transfer_status("Import cancelled.".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let pending_settings_import = std::sync::Arc::clone(&pending_settings_import);
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        let settings_file_path = settings_file_path.clone();
        let transfer_available = settings_transfer_available;
        #[cfg(all(feature = "media-live", windows))]
        let media_worker_slot = Rc::clone(&media_worker_slot);
        ui.on_settings_import_confirmed(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_settings_import_pending(false);
            if !transfer_available {
                pending_settings_import.lock().expect("pending settings import mutex poisoned").take();
                ui.set_settings_transfer_status("Settings import is unavailable in this build.".into());
                return;
            }
            let Some(imported) = pending_settings_import.lock().expect("pending settings import mutex poisoned").take() else {
                ui.set_settings_transfer_status("Choose and review a settings file first.".into());
                return;
            };
            let current = settings_snapshot(
                &state.borrow(),
                &media_selection_state.borrow(),
                current_window_geometry(&ui),
            );
            let backup_path = match settings::create_import_backup(&settings_file_path, &current) {
                Ok(path) => path,
                Err(error) => {
                    ui.set_settings_transfer_status(
                        format!("Import stopped; backup failed: {error}").into(),
                    );
                    return;
                }
            };

            let imported_geometry = imported.window_geometry;
            let imported_selection =
                media::MediaSelection::parse(&imported.media_selection);
            *media_selection_state.borrow_mut() = imported_selection.clone();
            #[cfg(all(feature = "media-live", windows))]
            if let Some(worker) = media_worker_slot.borrow().as_ref() {
                let _ = worker.set_selection(imported_selection.clone());
            }
            {
                let mut state = state.borrow_mut();
                state.selected_tab = imported.selected_tab.clone();
                state.larger_text = imported.larger_text;
                state.light_theme = imported.light_theme;
                state.accent_theme = imported.accent_theme.clone();
                state.remember_last_tab = imported.remember_last_tab;
                state.cpu_temp_limit_c = imported.cpu_temp_limit_c;
                state.gpu_temp_limit_c = imported.gpu_temp_limit_c;
                state.search_browser = imported.search_browser.clone();
                state.search_url = imported.search_url.clone();
            }
            #[cfg(all(windows, feature = "ai-voice"))]
            if imported.selected_tab != "AI" {
                ui.global::<VoiceDictation>().invoke_invalidate();
            }
            ui.set_selected_tab(imported.selected_tab.clone().into());
            ui.set_larger_text(imported.larger_text);
            ui.set_light_theme(imported.light_theme);
            ui.global::<ThemePalette>().set_light(imported.light_theme);
            ui.set_accent_theme(imported.accent_theme.clone().into());
            ui.global::<ThemePalette>()
                .set_accent_theme(imported.accent_theme.clone().into());
            ui.set_remember_last_tab(imported.remember_last_tab);
            ui.set_cpu_temp_limit_c(imported.cpu_temp_limit_c);
            ui.set_gpu_temp_limit_c(imported.gpu_temp_limit_c);
            ui.set_search_browser(imported.search_browser.clone().into());
            ui.set_search_url(imported.search_url.clone().into());
            ui.set_search_settings_status("Search settings imported".into());
            ui.set_media_selection_text(imported_selection.label().into());
            ui.set_media_status_text(
                format!("Media · session preference: {}", imported_selection.label()).into(),
            );

            if imported_geometry.is_some() {
                restore_window_geometry(&ui, imported_geometry);
            }
            let window_geometry = imported_geometry.or_else(|| current_window_geometry(&ui));
            *window_geometry_state.borrow_mut() = window_geometry;
            if let Some(writer) = settings_writer.as_ref() {
                let imported_snapshot = settings_snapshot(
                    &state.borrow(),
                    &media_selection_state.borrow(),
                    window_geometry,
                );
                writer.submit(imported_snapshot);
            }
            let backup_name = backup_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "backup".into());
            info!("preferences imported; backup={}", backup_path.display());
            ui.set_settings_transfer_status(
                format!("Preferences imported. Backup: {backup_name}").into(),
            );
        });
    }

    #[cfg(all(feature = "telemetry-live", windows))]
    let _telemetry_live = {
        let worker = Rc::new(
            darkboard_poc::system_telemetry::SystemTelemetryWorker::start("C:\\", 1_000, 500)
                .map_err(slint::PlatformError::Other)?,
        );
        let worker_for_timer = Rc::clone(&worker);
        let state = Rc::clone(&state);
        let attention_model = Rc::clone(&attention_model);
        let activity_history = Rc::clone(&activity_history);
        let weak = ui.as_weak();
        let timer = Timer::default();
        let notify_user = Rc::clone(&notify_user);
        let mut thermal_states: [Option<bool>; 2] = [None, None];
        let mut known_attention: Option<std::collections::BTreeSet<String>> = None;
        let mut next_poll = Instant::now();
        timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let now = Instant::now();
            let visible = ui.get_dashboard_visible();
            if !visible {
                next_poll = now;
            } else if now >= next_poll && worker_for_timer.request_poll(true).is_ok() {
                next_poll = now + Duration::from_millis(1_000);
            }

            while let Some(event) = worker_for_timer.try_recv() {
                match event {
                    darkboard_poc::system_telemetry::TelemetryWorkerEvent::Snapshot {
                        request_id,
                        snapshot,
                        ..
                    } => {
                        let metric_details = telemetry_metric_details(&snapshot);
                        let cpu_heading = telemetry_cpu_heading(&snapshot);
                        let gpu_heading = telemetry_gpu_heading(&snapshot);
                        #[cfg(all(
                            feature = "telemetry-live",
                            feature = "gpu-adapters-live",
                            windows
                        ))]
                        let gpu_adapter_surface =
                            darkboard_poc::gpu_surface::RuntimeGpuAdapterSnapshot::from_snapshot(
                                snapshot.generation,
                                &snapshot.gpu_adapters,
                            );
                        let cpu_temperature = snapshot.cpu_temperature_c;
                        let gpu_temperature = snapshot.gpu_temperature_c;
                        let (cpu_limit_c, gpu_limit_c) = {
                            let state = state.borrow();
                            (state.cpu_temp_limit_c, state.gpu_temp_limit_c)
                        };
                        let cpu_fresh = snapshot.cpu.status
                            == darkboard_poc::system_telemetry::ReadingStatus::Fresh;
                        let (labels, metrics, status, attention_summary) = {
                            let mut state = state.borrow_mut();
                            let snapshot = snapshot.into_runtime_snapshot();
                            if snapshot.generation >= state.telemetry_generation {
                                activity_history.borrow_mut().record_telemetry(
                                    Some(&snapshot),
                                    activity_started.elapsed().as_millis() as u64,
                                );
                            }
                            state.apply(state::AppEvent::RuntimeTelemetry(snapshot));
                            #[cfg(all(
                                feature = "telemetry-live",
                                feature = "gpu-adapters-live",
                                windows
                            ))]
                            state.apply(state::AppEvent::GpuAdapters(gpu_adapter_surface));
                            let attention_summary = evaluate_attention(
                                &mut attention_model.borrow_mut(),
                                &state,
                                weather::now_ms(),
                            );
                            (
                                state.metric_labels(),
                                state.metrics,
                                state.telemetry_status_label(),
                                attention_summary,
                            )
                        };
                        apply_metric_labels(&ui, labels, metrics);
                        apply_metric_details(&ui, metric_details);
                        ui.set_cpu_heading_text(cpu_heading.into());
                        ui.set_gpu_heading_text(gpu_heading.into());
                        let mut new_alert = false;
                        let mut alert_labels = Vec::new();
                        for (index, label, value, threshold) in [
                            (0, "CPU", cpu_temperature, cpu_limit_c),
                            (1, "GPU", gpu_temperature, gpu_limit_c),
                        ] {
                            if let Some(value) = value.filter(|v| {
                                v.is_finite() && (-10.0..150.0).contains(v)
                            }) {
                                let previous = thermal_states[index];
                                let current = if previous == Some(true) { value > threshold - 3.0 } else { value > threshold };
                                if previous == Some(false) && current {
                                    new_alert = true;
                                    alert_labels.push(format!("{label} temperature {:.0}°C", value));
                                }
                                thermal_states[index] = Some(current);
                            }
                        }
                        let current_issues: std::collections::BTreeSet<String> = attention_summary.issues.iter().map(|i| i.issue_id.clone()).collect();
                        if let Some(previous) = &known_attention {
                            for issue in &attention_summary.issues {
                                if !previous.contains(&issue.issue_id) {
                                    new_alert = true;
                                    alert_labels.push(issue.label.clone());
                                }
                            }
                        }
                        known_attention = Some(current_issues);
                        if new_alert {
                            let detail = if alert_labels.is_empty() {
                                format!("System alert · {}", attention_summary.label)
                            } else {
                                format!("System alert · {}", alert_labels.join(" · "))
                            };
                            notify_user("system-alerts", &detail);
                        }
                        apply_temperature_badges(
                            &ui,
                            cpu_temperature,
                            gpu_temperature,
                            cpu_limit_c,
                            gpu_limit_c,
                        );
                        let cpu_status = if cpu_fresh { " · CPU fresh" } else { "" };
                        ui.set_telemetry_status_text(
                            format!("{status} · sample {request_id}{cpu_status}").into(),
                        );
                        ui.set_thermal_status_text(
                            thermal_status_label(cpu_temperature, gpu_temperature).into(),
                        );
                        ui.set_home_attention(attention_summary.label.into());
                        #[cfg(all(
                            feature = "telemetry-live",
                            feature = "gpu-adapters-live",
                            windows
                        ))]
                        {
                            let state = state.borrow();
                            apply_gpu_adapter_rows(&ui, state.gpu_adapter_rows());
                            ui.set_gpu_adapter_status_text(state.gpu_adapter_status_label().into());
                        }
                    }
                    darkboard_poc::system_telemetry::TelemetryWorkerEvent::TimedOut {
                        provider_generation,
                        ..
                    }
                    | darkboard_poc::system_telemetry::TelemetryWorkerEvent::Discarded {
                        provider_generation,
                        ..
                    } => {
                        let (status, attention_summary) = {
                            let mut state = state.borrow_mut();
                            state.apply(state::AppEvent::RuntimeTelemetryStatus {
                                generation: provider_generation,
                                status: state::SnapshotStatus::Stale,
                            });
                            #[cfg(all(
                                feature = "telemetry-live",
                                feature = "gpu-adapters-live",
                                windows
                            ))]
                            state.apply(state::AppEvent::GpuAdapterStatus {
                                generation: provider_generation,
                                status: state::SnapshotStatus::Stale,
                            });
                            let attention_summary = evaluate_attention(
                                &mut attention_model.borrow_mut(),
                                &state,
                                weather::now_ms(),
                            );
                            if provider_generation >= state.telemetry_generation {
                                activity_history.borrow_mut().record_telemetry(
                                    None,
                                    activity_started.elapsed().as_millis() as u64,
                                );
                            }
                            (state.telemetry_status_label(), attention_summary)
                        };
                        ui.set_telemetry_status_text(status.into());
                        ui.set_thermal_status_text(thermal_status_label(None, None).into());
                        ui.set_home_attention(attention_summary.label.into());
                        #[cfg(all(
                            feature = "telemetry-live",
                            feature = "gpu-adapters-live",
                            windows
                        ))]
                        {
                            let adapter_status = state.borrow().gpu_adapter_status_label();
                            ui.set_gpu_adapter_status_text(adapter_status.into());
                        }
                    }
                    darkboard_poc::system_telemetry::TelemetryWorkerEvent::Skipped(_) => {}
                }
            }
        });
        ui.set_telemetry_status_text("Live telemetry · waiting for first sample".into());
        (timer, worker)
    };

    #[cfg(all(feature = "process-live", windows))]
    let _process_live = {
        use darkboard_poc::process_sampler::{ProcessSampleStatus, ProcessTelemetryWorker, ProcessWorkerEvent};
        use darkboard_poc::scheduling::StartDecision;

        const INTERVAL: Duration = Duration::from_secs(3);
        const TIMER_INTERVAL: Duration = Duration::from_millis(500);
        let worker = Rc::new(ProcessTelemetryWorker::start(512, 3_000, 1_500)
            .map_err(slint::PlatformError::Other)?);
        let worker_for_timer = Rc::clone(&worker);
        let state = Rc::clone(&state);
        let weak = ui.as_weak();
        let timer = Timer::default();
        let mut next_poll = Instant::now();
        let mut was_demanded = false;
        let mut needs_baseline = false;
        let mut last_fresh_at = None;
        let mut showing_cached = false;
        let mut displayed_age = None;
        timer.start(TimerMode::Repeated, TIMER_INTERVAL, move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let now = Instant::now();
            let demanded = ui.get_dashboard_visible() && state.borrow().selected_tab == "Performance";
            let mut rankings_changed = demanded && !was_demanded;
            if rankings_changed {
                needs_baseline = true;
                showing_cached = last_fresh_at.is_some();
                next_poll = now;
            }
            was_demanded = demanded;
            let mut status_changed = rankings_changed;

            while let Some(event) = worker_for_timer.try_recv() {
                match event {
                    ProcessWorkerEvent::Snapshot { snapshot, .. } => {
                        if !needs_baseline {
                            next_poll = now + INTERVAL;
                        }
                        if snapshot.status == ProcessSampleStatus::Priming && last_fresh_at.is_some() {
                            // The first post-entry sample establishes CPU deltas. Keep the last
                            // complete ranking visible during that interval.
                            showing_cached = true;
                            continue;
                        }
                        last_fresh_at = (snapshot.status == ProcessSampleStatus::Fresh).then_some(now);
                        showing_cached = needs_baseline && last_fresh_at.is_some();
                        state.borrow_mut().apply(state::AppEvent::ProcessTelemetry(
                            snapshot.into_runtime_snapshot(512),
                        ));
                        rankings_changed = true;
                        status_changed = true;
                    }
                    ProcessWorkerEvent::TimedOut { process_generation, .. }
                    | ProcessWorkerEvent::Discarded { process_generation, .. } => {
                        if !needs_baseline {
                            next_poll = now + INTERVAL;
                        }
                        state.borrow_mut().apply(state::AppEvent::ProcessTelemetryStatus {
                            generation: process_generation,
                            status: state::SnapshotStatus::Stale,
                        });
                        status_changed = true;
                    }
                    ProcessWorkerEvent::Skipped(StartDecision::NotDue { .. }) if !needs_baseline => {
                        next_poll = now + TIMER_INTERVAL;
                    }
                    ProcessWorkerEvent::Skipped(_) => {}
                }
            }
            if !demanded {
                return;
            }
            let cached_age = if showing_cached {
                last_fresh_at.map(|last| now.duration_since(last).as_secs())
            } else {
                None
            };
            if rankings_changed || status_changed || cached_age != displayed_age {
                let state = state.borrow();
                let snapshot = state.runtime_processes.as_ref();
                if rankings_changed {
                    apply_process_rankings(&ui, snapshot);
                }
                ui.set_process_short_status_text(process_rankings_status(snapshot, cached_age).into());
                displayed_age = cached_age;
            }
            if now >= next_poll {
                let queued = if needs_baseline {
                    worker_for_timer.request_poll_with_fresh_baseline()
                } else {
                    worker_for_timer.request_poll(true)
                };
                if queued.is_ok() {
                    darkboard_poc::debug!("process sample requested · fresh_baseline={needs_baseline}");
                    needs_baseline = false;
                    next_poll = now + INTERVAL;
                }
            }
        });
        apply_process_rankings(&ui, None);
        (timer, worker)
    };

    #[cfg(all(feature = "io-live", windows))]
    let _io_live = {
        let worker = Rc::new(
            darkboard_poc::io_sampler::IoTelemetryWorker::start(1_000, 500)
                .map_err(slint::PlatformError::Other)?,
        );
        let worker_for_timer = Rc::clone(&worker);
        let state = Rc::clone(&state);
        let activity_history = Rc::clone(&activity_history);
        let initial_io_rows = state.borrow().io_rows();
        let state_for_timer = Rc::clone(&state);
        let weak = ui.as_weak();
        let timer = Timer::default();
        let mut next_poll = Instant::now();
        timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let now = Instant::now();
            let visible = ui.get_dashboard_visible();
            if !visible {
                next_poll = now;
            } else if now >= next_poll && worker_for_timer.request_poll(true).is_ok() {
                next_poll = now + Duration::from_millis(1_000);
            }

            while let Some(event) = worker_for_timer.try_recv() {
                match event {
                    darkboard_poc::io_sampler::IoWorkerEvent::Snapshot { snapshot, .. } => {
                        let (rows, status) = {
                            let mut state = state_for_timer.borrow_mut();
                            let snapshot = snapshot.into_runtime_snapshot();
                            if snapshot.generation >= state.io_generation {
                                activity_history.borrow_mut().record_io(
                                    Some(&snapshot),
                                    activity_started.elapsed().as_millis() as u64,
                                );
                            }
                            state.apply(state::AppEvent::IoTelemetry(snapshot));
                            (state.io_rows(), state.io_status_label())
                        };
                        apply_io_rows(&ui, rows);
                        ui.set_io_status_text(status.into());
                    }
                    darkboard_poc::io_sampler::IoWorkerEvent::TimedOut {
                        io_generation, ..
                    }
                    | darkboard_poc::io_sampler::IoWorkerEvent::Discarded {
                        io_generation, ..
                    } => {
                        let status = {
                            let mut state = state_for_timer.borrow_mut();
                            state.apply(state::AppEvent::IoTelemetryStatus {
                                generation: io_generation,
                                status: state::SnapshotStatus::Stale,
                            });
                            if io_generation >= state.io_generation {
                                activity_history.borrow_mut().record_io(
                                    None,
                                    activity_started.elapsed().as_millis() as u64,
                                );
                            }
                            state.io_status_label()
                        };
                        ui.set_io_status_text(status.into());
                    }
                    darkboard_poc::io_sampler::IoWorkerEvent::Skipped(_) => {}
                }
            }
        });
        apply_io_rows(&ui, initial_io_rows);
        ui.set_io_status_text("I/O telemetry · waiting for first sample".into());
        (timer, worker)
    };

    #[cfg(feature = "shell-live")]
    let _tray = {
        let weak = ui.as_weak();
        shell_owner
            .start_listener(move || {
                let _ = weak.upgrade_in_event_loop(|ui| {
                    info!("activation received");
                    let _ = show_dashboard(&ui);
                    match darkboard_poc::shell::foreground_window(ui.window()) {
                        Ok(activated) => info!("activation foreground requested={activated}"),
                        Err(error) => warn!("activation foreground request failed: {error}"),
                    }
                });
            })
            .map_err(slint::PlatformError::Other)?;

        let tray = DarkboardTray::new()?;
        let weak_tray = tray.as_weak();
        let flash = Rc::new(theme_icons::TrayFlash::default());
        ui.on_tray_notification_requested(move || {
            if let Some(tray) = weak_tray.upgrade() {
                flash.request(&tray);
            }
        });
        match darkboard_poc::autostart::is_registered() {
            Ok(registered) => tray.set_autostart_enabled(registered),
            Err(error) => {
                tray.set_autostart_available(false);
                warn!("could not read Windows autostart: {error}");
            }
        }
        {
            let weak = tray.as_weak();
            tray.on_autostart_requested(move || {
                let Some(tray) = weak.upgrade() else {
                    return;
                };
                match darkboard_poc::autostart::is_registered() {
                    Ok(registered) => match darkboard_poc::autostart::set_registered(!registered) {
                        Ok(()) => tray.set_autostart_enabled(!registered),
                        Err(error) => {
                            tray.set_autostart_enabled(registered);
                            warn!("could not change Windows autostart: {error}");
                        }
                    },
                    Err(error) => {
                        tray.set_autostart_available(false);
                        warn!("could not read Windows autostart: {error}");
                    }
                }
            });
        }
        {
            let weak = ui.as_weak();
            let window_handle = native_window_handle;
            tray.on_toggle_dashboard(move || {
                if let Some(ui) = weak.upgrade() {
                    if native_window::is_visible(ui.window(), window_handle) {
                        minimize_dashboard(&ui);
                    } else {
                        let _ = show_dashboard(&ui);
                        match darkboard_poc::shell::foreground_window(ui.window()) {
                            Ok(activated) => info!("tray foreground requested={activated}"),
                            Err(error) => warn!("tray foreground request failed: {error}"),
                        }
                    }
                }
            });
        }
        {
            let weak = ui.as_weak();
            tray.on_preferences_requested(move || {
                if let Some(ui) = weak.upgrade() {
                    close_tool_panels(&ui);
                    ui.set_ai_config_open(false);
                    ui.set_preferences_open(true);
                    if let Err(error) = show_dashboard(&ui) {
                        warn!("could not open Preferences from the tray: {error}");
                        return;
                    }
                    match darkboard_poc::shell::foreground_window(ui.window()) {
                        Ok(activated) => {
                            info!("tray preferences foreground requested={activated}")
                        }
                        Err(error) => {
                            warn!("tray preferences foreground request failed: {error}")
                        }
                    }
                }
            });
        }
        let weak = ui.as_weak();
        let state = Rc::clone(&state);
        let media_selection_state = Rc::clone(&media_selection_state);
        let window_geometry_state = Rc::clone(&window_geometry_state);
        let settings_writer = settings_writer.clone();
        tray.on_exit_requested(move || {
            if let Some(ui) = weak.upgrade() {
                #[cfg(all(windows, feature = "ai-voice"))]
                ui.global::<VoiceDictation>().invoke_stop_accepting();
                let state = state.borrow();
                let selection = media_selection_state.borrow().clone();
                let geometry = current_window_geometry(&ui);
                *window_geometry_state.borrow_mut() = geometry;
                if let Some(writer) = settings_writer.as_ref() {
                    writer.submit(settings_snapshot(&state, &selection, geometry));
                }
            }
            slint::quit_event_loop().ok();
        });
        tray
    };

    {
        let weak = ui.as_weak();
        #[cfg(feature = "shell-live")]
        let weak_tray = _tray.as_weak();
        ui.on_native_icon_theme_changed(move || {
            if let Some(ui) = weak.upgrade() {
                apply_native_icons(
                    &ui,
                    #[cfg(feature = "shell-live")]
                    weak_tray.upgrade().as_ref(),
                );
            }
        });
        apply_native_icons(
            &ui,
            #[cfg(feature = "shell-live")]
            Some(&_tray),
        );
        #[cfg(feature = "shell-live")]
        _tray.show()?;
        #[cfg(windows)]
        theme_icons::initialize_taskbar_icon(&ui);
    }

    #[cfg(feature = "hook-live")]
    let _shortcut_hook = {
        let weak = ui.as_weak();
        let window_handle = native_window_handle;
        let restore_ui = weak.clone();
        match darkboard_poc::hooks::GlobalShortcutOwner::start_with_keyboard(move || {
            info!("shortcut visibility toggle received");
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let was_visible = native_window::is_visible(ui.window(), window_handle);
                ui.set_preferences_open(false);
                ui.set_timer_open(false);
                ui.set_terminal_open(false);
                if ui.get_calendar_open() {
                    ui.invoke_toggle_calendar();
                }
                if was_visible {
                    minimize_dashboard(&ui);
                } else {
                    let _ = show_dashboard(&ui);
                    if let Err(error) = darkboard_poc::shell::foreground_window(ui.window()) {
                        warn!("shortcut foreground request failed: {error}");
                    }
                }
            });
        }, move |result| {
            let _ = restore_ui.upgrade_in_event_loop(move |ui| {
                apply_keyboard_shortcut_result(&ui, result);
            });
        }) {
            Ok(owner) => {
                info!("shortcut hook enabled");
                let owner = Rc::new(owner);
                ui.set_keyboard_shortcut_busy(true);
                ui.set_keyboard_shortcut_available(true);
                {
                    let weak = ui.as_weak();
                    ui.on_keyboard_shortcut_capture(move |key, control, alt, shift, meta| {
                        if let Some(ui) = weak.upgrade() {
                            capture_keyboard_shortcut(&ui, key.as_str(), control, alt, shift, meta);
                        }
                    });
                }
                {
                    let weak = ui.as_weak();
                    let owner = Rc::clone(&owner);
                    ui.on_keyboard_shortcut_apply(move |input| {
                        if let Some(ui) = weak.upgrade() {
                            change_keyboard_shortcut(&ui, &owner, Some(input.as_str()));
                        }
                    });
                }
                {
                    let weak = ui.as_weak();
                    let owner = Rc::clone(&owner);
                    ui.on_keyboard_shortcut_clear(move || {
                        if let Some(ui) = weak.upgrade() {
                            change_keyboard_shortcut(&ui, &owner, None);
                        }
                    });
                }
                Some(owner)
            }
            Err(error) => {
                warn!("shortcut hook disabled: {error}");
                None
            }
        }
    };

    // `ComponentHandle::run()` uses the normal last-window-closed policy. A tray-resident
    // dashboard must keep its event loop alive after Escape hides the only window so the tray
    // callbacks can restore it. The tray Exit action is the explicit quit path.
    #[cfg(feature = "shell-live")]
    let result = {
        let show = if start_hidden {
            Ok(())
        } else {
            show_dashboard(&ui)
        };
        show.and_then(|()| slint::run_event_loop_until_quit())
    };
    #[cfg(not(feature = "shell-live"))]
    let result = {
        ui.set_dashboard_visible(true);
        ui.run()
    };
    #[cfg(all(windows, feature = "ai-voice"))]
    voice_runtime.shutdown(&ui);
    result
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        fs,
        io::Cursor,
        rc::Rc,
        sync::mpsc,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn youtube_stream_keeps_utf8_markers_when_diagnostics_are_not_utf8() {
        let input = b"warning: bad byte \x96\n__DARKBOARD_FILE__fullwidth \xef\xbc\xa1\xef\xbc\xa2\xef\xbc\xa3 .mp3\r\n";
        let (progress_tx, _progress_rx) = mpsc::channel();
        let output = super::read_youtube_stream(Cursor::new(input), progress_tx);

        assert_eq!(output.last_line.as_deref(), Some("warning: bad byte �"));
        assert_eq!(
            output.output_path,
            Some(std::path::PathBuf::from("fullwidth ＡＢＣ .mp3"))
        );
        assert_eq!(output.error, None);
    }

    #[test]
    fn relative_youtube_output_path_is_resolved_inside_the_download_directory() {
        let directory = std::path::Path::new("C:/Downloads");
        assert_eq!(
            super::resolve_youtube_reported_path(std::path::Path::new("nested/song.mp3"), directory),
            std::path::PathBuf::from("C:/Downloads/nested/song.mp3")
        );
    }

    #[test]
    fn youtube_video_output_accepts_regular_non_mp3_files() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "darkboard-youtube-output-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let output = directory.join("video.mkv");
        fs::write(&output, b"video").unwrap();

        assert_eq!(
            super::verify_youtube_output_path(
                &output,
                &directory,
                super::youtube::YoutubeFormat::BestVideo,
            ),
            Ok(output.canonicalize().unwrap())
        );
        assert_eq!(
            super::verify_youtube_output_path(
                &output,
                &directory,
                super::youtube::YoutubeFormat::Mp3,
            ),
            Err("yt-dlp did not produce an MP3 file".into())
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn activity_chart_path_preserves_zero_and_omits_missing() {
        let path = super::activity_chart_path(&[0.0, -1.0, 1.0]);
        assert_eq!(path.matches('M').count(), 2);
        assert!(path.contains("100.00"));
        assert!(path.contains("0.00"));
    }

    #[test]
    fn clipboard_baseline_skips_paused_reads_and_repeated_text() {
        let mut baseline = super::ClipboardBaseline::default();
        assert_eq!(baseline.read_change(false, || panic!("paused clipboard read")), Ok(None));

        assert_eq!(baseline.read_change(true, || Err(())), Err(()));
        assert_eq!(baseline.read_change(true, || Ok(Some("Before resume".into()))), Ok(None));
        let unicode = "café 📋";
        assert_eq!(baseline.read_change(true, || Ok(Some(unicode.into()))), Ok(Some(unicode.into())));
        assert_eq!(baseline.read_change(true, || Ok(Some(unicode.into()))), Ok(None));

        baseline.reset(false);
        assert_eq!(baseline.read_change(true, || Ok(Some("Copied while paused".into()))), Ok(None));
    }

    /// Guards the Home Lab timer fix: edition 2024 keeps an `if let` scrutinee temporary
    /// alive for the whole body, so a `borrow_mut()` on the same cell inside the body panics.
    #[test]
    fn binding_a_borrow_clone_out_first_allows_nested_borrow_mut() {
        let last_snapshot = Rc::new(RefCell::new(Some(1_u32)));

        let snapshot = *last_snapshot.borrow();
        if let Some(snapshot) = snapshot {
            *last_snapshot.borrow_mut() = Some(snapshot + 1);
        }

        assert_eq!(*last_snapshot.borrow(), Some(2));
    }

    #[cfg(any(feature = "ai-local", feature = "codex-live"))]
    #[test]
    fn ai_context_limit_is_byte_bounded_at_a_character_boundary() {
        let body = "🙂".repeat(super::MAX_AI_CONTEXT_BYTES);
        let text = super::bounded_ai_context("test", "now", body);
        assert!(text.len() <= super::MAX_AI_CONTEXT_BYTES);
        assert!(text.ends_with("[Context truncated to 16 KiB]"));
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }

    #[cfg(any(feature = "ai-local", feature = "codex-live"))]
    #[test]
    fn ai_context_preview_keeps_source_and_capture_time_when_body_is_empty() {
        assert_eq!(
            super::bounded_ai_context("weather", "2026-11-26 15:00", String::new()),
            "Source: weather\nCaptured: 2026-11-26 15:00\n\n"
        );
    }
}
