pub mod activity;
#[cfg(all(windows, feature = "ai-local"))]
pub mod ai_chat;
#[cfg(all(windows, feature = "ai-local"))]
pub mod ai_web_search;
#[cfg(feature = "ai-local")]
pub mod ai_tools;
#[cfg(all(windows, feature = "telemetry-platform"))]
pub mod afterburner_temperature;
pub mod app_log;
pub mod attention;
pub mod audio;
#[cfg(all(windows, feature = "media-live"))]
pub mod browser_history;
#[cfg(all(windows, feature = "shell-live"))]
pub mod autostart;
pub mod codex;
pub mod clipboard;
pub mod calculator;
pub mod cursor_monitor;
pub mod drive;
pub mod fixtures;
pub mod geometry;
pub mod home;
pub mod lab;
pub mod media;
pub mod notes;
pub mod notification_sound;
pub mod reminders;
pub mod rates;
pub mod scheduling;
pub mod settings;
pub mod settings_file_picker;
pub mod shortcut;
pub mod state;
pub mod temperature;
pub mod todo;
pub mod water;
pub mod utilities;
pub mod weather;
pub mod youtube;

#[cfg(feature = "codex-live")]
mod codex_history;
#[cfg(feature = "codex-live")]
pub mod codex_live;
#[cfg(feature = "copilot-live")]
pub mod copilot_live;

#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
pub mod codex_image;
#[cfg(any(feature = "ai-local", feature = "codex-live", feature = "copilot-live"))]
pub mod ai_attachments;

#[cfg(any(feature = "codex-live", feature = "copilot-live"))]
pub mod workspace_picker;

#[cfg(feature = "weather-live")]
pub mod weather_live;

#[cfg(any(
    feature = "weather-live",
    all(windows, feature = "lab-live"),
    all(windows, feature = "ai-local")
))]
mod win_http;

#[cfg(all(feature = "media-live", windows))]
pub mod media_live;

#[cfg(all(feature = "lab-live", windows))]
pub mod lab_live;

#[cfg(feature = "telemetry-platform")]
pub mod system_telemetry;

#[cfg(all(feature = "drive-live", windows))]
pub mod drive_sampler;

#[cfg(all(feature = "telemetry-platform", feature = "gpu-adapters-live"))]
pub mod gpu_adapter;

#[cfg(all(windows, feature = "gpu-adapters-live"))]
pub mod gpu_surface;

#[cfg(all(windows, feature = "gpu-adapters-live"))]
pub mod nvidia_temperature;

#[cfg(feature = "telemetry-platform")]
pub mod process_sampler;

#[cfg(feature = "telemetry-platform")]
pub mod io_sampler;

#[cfg(feature = "shell-platform")]
pub mod shell;

#[cfg(feature = "shell-platform")]
pub mod hooks;

#[cfg(all(feature = "shell-platform", windows))]
pub mod desktop;

#[cfg(all(feature = "window-platform", windows))]
pub mod native_window;
