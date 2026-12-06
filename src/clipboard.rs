//! Small, in-memory text clipboard history for the dashboard dock.
//!
//! Clipboard contents are not written to disk. The reader only accepts bounded
//! Unicode text; images and files stay outside this history.

use std::{
    fs, io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_HISTORY_ITEMS: usize = 30;
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;

pub fn load_capture_enabled(path: &Path) -> io::Result<bool> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let preference: serde_json::Value = serde_json::from_slice(&contents)?;
    preference
        .get("capture_enabled")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid capture preference"))
}

pub fn save_capture_enabled(path: &Path, enabled: bool) -> io::Result<()> {
    crate::settings::write_json_atomic(path, &serde_json::json!({ "capture_enabled": enabled }))
}

#[cfg(all(
    windows,
    any(
        feature = "home-platform",
        feature = "ai-local",
        feature = "codex-live",
        feature = "copilot-live"
    )
))]
pub use listener::ClipboardListener;

#[cfg(all(
    windows,
    any(
        feature = "home-platform",
        feature = "ai-local",
        feature = "codex-live",
        feature = "copilot-live"
    )
))]
mod listener {
    use std::{
        cell::RefCell,
        collections::HashMap,
        io,
        panic::{AssertUnwindSafe, catch_unwind},
        ptr::{null, null_mut},
        rc::Rc,
        sync::OnceLock,
    };
    use windows_sys::{
        Win32::{
            Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM},
            System::{
                DataExchange::{AddClipboardFormatListener, RemoveClipboardFormatListener},
                LibraryLoader::GetModuleHandleW,
            },
            UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, RegisterClassW,
                WM_CLIPBOARDUPDATE, WNDCLASSW,
            },
        },
        w,
    };

    const CLASS_NAME: *const u16 = w!("DarkboardClipboardListener");

    thread_local! {
        static CALLBACKS: RefCell<HashMap<HWND, Rc<dyn Fn()>>> = RefCell::default();
    }

    pub struct ClipboardListener(HWND);

    impl ClipboardListener {
        /// Registers a message-only window on the Slint event-loop thread.
        /// Keep the listener alive as long as notifications are needed.
        pub fn start(on_change: impl Fn() + 'static) -> io::Result<Self> {
            let module = unsafe { GetModuleHandleW(null()) };
            if module.is_null() {
                return Err(io::Error::last_os_error());
            }

            // Windows releases application window classes when the process exits.
            static REGISTERED: OnceLock<Result<(), i32>> = OnceLock::new();
            if let Err(error) = REGISTERED.get_or_init(|| {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: module,
                    lpszClassName: CLASS_NAME,
                    ..WNDCLASSW::default()
                };
                if unsafe { RegisterClassW(&class) } == 0 {
                    return Err(unsafe { GetLastError() } as i32);
                }
                Ok(())
            }) {
                return Err(io::Error::from_raw_os_error(*error));
            }

            let window = unsafe {
                CreateWindowExW(
                    0,
                    CLASS_NAME,
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    module,
                    null(),
                )
            };
            if window.is_null() {
                return Err(io::Error::last_os_error());
            }

            let listener = Self(window);
            if unsafe { AddClipboardFormatListener(window) } == 0 {
                return Err(io::Error::last_os_error());
            }
            CALLBACKS.with(|callbacks| {
                callbacks.borrow_mut().insert(window, Rc::new(on_change));
            });
            Ok(listener)
        }
    }

    impl Drop for ClipboardListener {
        fn drop(&mut self) {
            let _callback = CALLBACKS.try_with(|callbacks| callbacks.borrow_mut().remove(&self.0));
            unsafe {
                RemoveClipboardFormatListener(self.0);
                DestroyWindow(self.0);
            }
        }
    }

    unsafe extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CLIPBOARDUPDATE {
            let on_change = CALLBACKS
                .try_with(|callbacks| callbacks.try_borrow().ok()?.get(&window).map(Rc::downgrade))
                .ok()
                .flatten();
            if let Some(on_change) = on_change {
                // Post back to Slint before reading the clipboard or changing UI state.
                // The weak handle also cancels the notification if the listener is dropped.
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let _ = slint::spawn_local(async move {
                        if let Some(on_change) = on_change.upgrade() {
                            on_change();
                        }
                    });
                }));
            }
            return 0;
        }
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

#[derive(Clone, Debug)]
pub struct ClipboardEntry {
    pub text: String,
    pub pinned: bool,
    pub captured_unix_ms: u64,
    sequence: u64,
}

#[derive(Debug, Default)]
pub struct ClipboardHistory {
    entries: Vec<ClipboardEntry>,
    sequence: u64,
}

impl ClipboardHistory {
    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }

    /// Adds a distinct non-empty clip and moves duplicate content to the top.
    pub fn capture(&mut self, text: String) -> bool {
        if text.trim().is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return false;
        }

        self.sequence = self.sequence.wrapping_add(1);
        let pinned = self
            .entries
            .iter()
            .position(|entry| entry.text == text)
            .map(|index| self.entries.remove(index).pinned)
            .unwrap_or(false);
        self.entries.insert(
            0,
            ClipboardEntry {
                text,
                pinned,
                captured_unix_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                sequence: self.sequence,
            },
        );
        self.sort_entries();

        if self.entries.len() > MAX_HISTORY_ITEMS {
            if let Some(index) = self.entries.iter().rposition(|entry| !entry.pinned) {
                self.entries.remove(index);
            } else {
                self.entries.pop();
            }
        }
        true
    }

    pub fn toggle_pin(&mut self, index: usize) -> Option<bool> {
        let entry = self.entries.get_mut(index)?;
        entry.pinned = !entry.pinned;
        let pinned = entry.pinned;
        self.sort_entries();
        Some(pinned)
    }

    pub fn remove(&mut self, index: usize) -> bool {
        if index >= self.entries.len() {
            return false;
        }
        self.entries.remove(index);
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn text_at(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|entry| entry.text.as_str())
    }

    fn sort_entries(&mut self) {
        self.entries
            .sort_by_key(|entry| (!entry.pinned, std::cmp::Reverse(entry.sequence)));
    }
}

pub fn preview(text: &str) -> String {
    const MAX_PREVIEW_CHARS: usize = 240;
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut preview: String = collapsed.chars().take(MAX_PREVIEW_CHARS).collect();
    if collapsed.chars().count() > MAX_PREVIEW_CHARS {
        preview.push('…');
    }
    preview
}

/// Reads plain Unicode text from the Windows clipboard. `Err(())` means the
/// clipboard was temporarily busy; `Ok(None)` means it currently has no bounded
/// text payload.
#[cfg(all(windows, feature = "home-platform"))]
pub fn read_text() -> Result<Option<String>, ()> {
    use std::{mem::size_of, ptr::null_mut, slice};
    use windows_sys::Win32::System::{
        DataExchange::{GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize},
        Ole::CF_UNICODETEXT,
    };

    if unsafe { OpenClipboard(null_mut()) } == 0 {
        return Err(());
    }
    let _clipboard_guard = ClipboardGuard;
    let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT)) };
    if handle.is_null() {
        return Ok(None);
    }

    let byte_count = unsafe { GlobalSize(handle) };
    if byte_count < size_of::<u16>() || byte_count > MAX_CLIPBOARD_BYTES {
        return Ok(None);
    }
    let data = unsafe { GlobalLock(handle) } as *const u16;
    if data.is_null() {
        return Err(());
    }
    let _global_guard = GlobalLockGuard(handle);
    let units = byte_count / size_of::<u16>();
    let buffer = unsafe { slice::from_raw_parts(data, units) };
    let length = buffer.iter().position(|unit| *unit == 0).unwrap_or(units);
    let text = String::from_utf16_lossy(&buffer[..length]);
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

#[cfg(not(all(windows, feature = "home-platform")))]
pub fn read_text() -> Result<Option<String>, ()> {
    Ok(None)
}

#[cfg(all(windows, feature = "home-platform"))]
struct ClipboardGuard;

#[cfg(all(windows, feature = "home-platform"))]
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::System::DataExchange::CloseClipboard;
        unsafe { CloseClipboard() };
    }
}

#[cfg(all(windows, feature = "home-platform"))]
struct GlobalLockGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(all(windows, feature = "home-platform"))]
impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::GlobalUnlock;
        unsafe { GlobalUnlock(self.0) };
    }
}

pub fn captured_at_label(unix_ms: u64) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let elapsed = now_ms.saturating_sub(unix_ms);
    if elapsed < 60_000 {
        "Just now".to_string()
    } else if elapsed < 3_600_000 {
        format!("{}m ago", elapsed / 60_000)
    } else {
        format!("{}h ago", elapsed / 3_600_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_preference_defaults_round_trips_and_rejects_invalid_data() {
        let path = std::env::temp_dir().join(format!(
            "darkboard-capture-preference-{}-{}.json",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));

        assert!(load_capture_enabled(&path).unwrap());
        save_capture_enabled(&path, false).unwrap();
        assert!(!load_capture_enabled(&path).unwrap());
        save_capture_enabled(&path, true).unwrap();
        assert!(load_capture_enabled(&path).unwrap());

        for malformed in ["{}", "{\"capture_enabled\":null}", "[false]"] {
            fs::write(&path, malformed).unwrap();
            assert_eq!(
                load_capture_enabled(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
            );
        }
        fs::remove_file(path).unwrap();
    }
}
