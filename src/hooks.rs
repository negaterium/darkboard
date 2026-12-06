#![cfg(windows)]

use std::{
    cell::OnceCell,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender, sync_channel},
    },
    thread,
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WAIT_FAILED, WPARAM},
    System::Threading::{CreateEventW, INFINITE, SetEvent},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_LSHIFT, VK_RSHIFT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, HC_ACTION, HHOOK, MSG, MWMO_INPUTAVAILABLE,
            MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, WH_MOUSE_LL, WM_HOTKEY, WM_MBUTTONDOWN,
            WM_MBUTTONUP, WM_QUIT,
        },
    },
};

use crate::{settings, shortcut::keyboard::Hotkey};

thread_local! {
    // Windows calls the low-level hook on the thread that installed it.
    static HOOK_STATE: OnceCell<Arc<HookState>> = const { OnceCell::new() };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookStats {
    pub toggle_requests: u32,
    pub consumed_middle_events: u32,
    pub passed_middle_events: u32,
}

struct HookState {
    wake_event: OwnedHandle,
    stop_requested: AtomicBool,
    consume_middle_up: AtomicBool,
    toggle_requests: AtomicU32,
    consumed_middle: AtomicU32,
    passed_middle: AtomicU32,
}

impl HookState {
    fn new() -> Result<Self, String> {
        // An auto-reset event retains a wake even if the thread hasn't entered its wait.
        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        if event.is_null() {
            return Err(format!(
                "could not create shortcut wake event: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(Self {
            wake_event: unsafe { OwnedHandle::from_raw_handle(event) },
            stop_requested: AtomicBool::new(false),
            consume_middle_up: AtomicBool::new(false),
            toggle_requests: AtomicU32::new(0),
            consumed_middle: AtomicU32::new(0),
            passed_middle: AtomicU32::new(0),
        })
    }

    fn wake(&self) {
        unsafe { SetEvent(self.wake_event.as_raw_handle()) };
    }

    fn stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        self.wake();
    }
}

type HotkeyReply = Box<dyn FnOnce(Result<Option<String>, String>) + Send>;

struct HotkeyRequest {
    next: Option<Hotkey>,
    reply: HotkeyReply,
}

pub struct GlobalShortcutOwner {
    state: Arc<HookState>,
    hotkey_tx: Sender<HotkeyRequest>,
    thread: Option<thread::JoinHandle<Result<(), String>>>,
}

impl GlobalShortcutOwner {
    pub fn start<F>(on_toggle: F) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::start_inner(on_toggle, None)
    }

    pub fn start_with_keyboard<F, R>(on_toggle: F, on_restore: R) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
        R: FnOnce(Result<Option<String>, String>) + Send + 'static,
    {
        Self::start_inner(on_toggle, Some(Box::new(on_restore)))
    }

    fn start_inner<F>(on_toggle: F, on_restore: Option<HotkeyReply>) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let state = Arc::new(HookState::new()?);
        let (ready_tx, ready_rx) = sync_channel(1);
        let (hotkey_tx, hotkey_rx) = mpsc::channel();
        let thread_state = Arc::clone(&state);
        let thread = thread::spawn(move || {
            hook_thread_main(ready_tx, thread_state, on_toggle, hotkey_rx, on_restore)
        });
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = thread.join();
                return Err(error);
            }
            Err(error) => {
                // The worker observes cancellation after startup returns, even if it
                // has yet to create a Windows message queue.
                state.stop();
                return Err(format!("hook thread did not start: {error}"));
            }
        }

        Ok(Self {
            state,
            hotkey_tx,
            thread: Some(thread),
        })
    }

    pub fn change_keyboard_hotkey<R>(&self, input: Option<&str>, on_result: R) -> Result<(), String>
    where
        R: FnOnce(Result<Option<String>, String>) + Send + 'static,
    {
        let next = input
            .map(Hotkey::parse)
            .transpose()
            .map_err(str::to_owned)?;
        self.hotkey_tx
            .send(HotkeyRequest {
                next,
                reply: Box::new(on_result),
            })
            .map_err(|_| "Windows shortcut service is unavailable.".to_string())?;
        self.state.wake();
        Ok(())
    }

    pub fn stats(&self) -> HookStats {
        HookStats {
            toggle_requests: self.state.toggle_requests.load(Ordering::Acquire),
            consumed_middle_events: self.state.consumed_middle.load(Ordering::Acquire),
            passed_middle_events: self.state.passed_middle.load(Ordering::Acquire),
        }
    }
}

impl Drop for GlobalShortcutOwner {
    fn drop(&mut self) {
        self.state.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hook_thread_main(
    ready_tx: SyncSender<Result<(), String>>,
    state: Arc<HookState>,
    callback: impl Fn(),
    hotkey_rx: Receiver<HotkeyRequest>,
    on_restore: Option<HotkeyReply>,
) -> Result<(), String> {
    let desktop_name = match crate::desktop::current_thread_desktop_name() {
        Ok(name) => name,
        Err(error) => {
            let _ = ready_tx.send(Err(error.clone()));
            return Err(error);
        }
    };
    if !desktop_name.eq_ignore_ascii_case("Default") {
        let error = format!("global shortcut disabled on thread desktop '{desktop_name}'");
        let _ = ready_tx.send(Err(error.clone()));
        return Err(error);
    }

    if state.stop_requested.load(Ordering::Acquire) {
        return Ok(());
    }

    let mut message = MSG::default();
    unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) };
    HOOK_STATE.with(|hook_state| {
        let _ = hook_state.set(Arc::clone(&state));
    });

    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), null_mut(), 0) };
    let _mouse_hook = if mouse_hook.is_null() {
        let error = format!(
            "mouse hook installation failed: {}",
            io::Error::last_os_error()
        );
        if on_restore.is_none() {
            let _ = ready_tx.send(Err(error.clone()));
            return Err(error);
        }
        crate::warn!("{error}");
        None
    } else {
        Some(MouseHook(mouse_hook))
    };

    if state.stop_requested.load(Ordering::Acquire) || ready_tx.send(Ok(())).is_err() {
        return Ok(());
    }
    let mut keyboard = on_restore.map(|on_restore| {
        let mut keyboard = KeyboardShortcut::new(
            settings::settings_path().with_file_name("show-hide-shortcut.json"),
        );
        on_restore(keyboard.restore());
        keyboard
    });

    let wake_event = state.wake_event.as_raw_handle();
    while !state.stop_requested.load(Ordering::Acquire) {
        let result = unsafe {
            MsgWaitForMultipleObjectsEx(1, &wake_event, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if result == WAIT_FAILED {
            let error = format!(
                "shortcut message wait failed: {}",
                io::Error::last_os_error()
            );
            crate::warn!("{error}");
            return Err(error);
        }

        while !state.stop_requested.load(Ordering::Acquire) {
            let Ok(request) = hotkey_rx.try_recv() else {
                break;
            };
            let result = match keyboard.as_mut() {
                Some(keyboard) => keyboard.change(request.next),
                None => Err("Windows keyboard shortcuts are unavailable.".into()),
            };
            (request.reply)(result);
        }
        while !state.stop_requested.load(Ordering::Acquire)
            && unsafe { PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) } != 0
        {
            if message.message == WM_QUIT {
                state.stop_requested.store(true, Ordering::Release);
                break;
            }
            if message.message == WM_HOTKEY {
                if keyboard
                    .as_ref()
                    .is_some_and(|keyboard| keyboard.matches(&message))
                {
                    state.toggle_requests.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }

        let pending = state.toggle_requests.swap(0, Ordering::AcqRel);
        for _ in 0..pending {
            callback();
        }
    }
    Ok(())
}

struct MouseHook(HHOOK);

impl Drop for MouseHook {
    fn drop(&mut self) {
        unsafe { UnhookWindowsHookEx(self.0) };
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SavedKeyboardShortcut {
    shortcut: Option<String>,
}

struct KeyboardShortcut {
    path: PathBuf,
    active: Option<(i32, Hotkey)>,
}

impl KeyboardShortcut {
    fn new(path: PathBuf) -> Self {
        Self { path, active: None }
    }

    fn restore(&mut self) -> Result<Option<String>, String> {
        let Some(hotkey) = load_keyboard_shortcut(&self.path)? else {
            return Ok(None);
        };
        register_hotkey(1, hotkey)?;
        self.active = Some((1, hotkey));
        Ok(Some(hotkey.to_string()))
    }

    fn change(&mut self, next: Option<Hotkey>) -> Result<Option<String>, String> {
        let label = next.map(|hotkey| hotkey.to_string());
        if next.is_some() && self.active.map(|(_, hotkey)| hotkey) == next {
            return Ok(label);
        }

        // Keep the previous shortcut registered until the new one is accepted and saved.
        let next_id = if self.active.is_some_and(|(id, _)| id == 1) {
            2
        } else {
            1
        };
        if let Some(hotkey) = next {
            register_hotkey(next_id, hotkey)?;
        }

        let saved = SavedKeyboardShortcut {
            shortcut: label.clone(),
        };
        if let Err(error) = settings::write_json_atomic(&self.path, &saved) {
            if next.is_some() {
                unregister_hotkey(next_id);
            }
            return Err(format!("Could not save the keyboard shortcut: {error}"));
        }

        if let Some((id, _)) = self.active.take() {
            unregister_hotkey(id);
        }
        self.active = next.map(|hotkey| (next_id, hotkey));
        Ok(label)
    }

    fn matches(&self, message: &MSG) -> bool {
        self.active.is_some_and(|(id, hotkey)| {
            message.wParam == id as usize
                && ((message.lParam as u32) & 0x000F) == hotkey.modifiers
                && ((message.lParam as u32) >> 16) == hotkey.key
        })
    }
}

impl Drop for KeyboardShortcut {
    fn drop(&mut self) {
        if let Some((id, _)) = self.active {
            unregister_hotkey(id);
        }
    }
}

fn load_keyboard_shortcut(path: &Path) -> Result<Option<Hotkey>, String> {
    use std::io::Read;

    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Could not open the saved keyboard shortcut: {error}"
            ));
        }
    };
    let mut text = String::new();
    file.take(1025)
        .read_to_string(&mut text)
        .map_err(|error| format!("Could not read the saved keyboard shortcut: {error}"))?;
    if text.len() > 1024 {
        return Err("The saved keyboard shortcut file is too large.".into());
    }
    let saved: SavedKeyboardShortcut = serde_json::from_str(&text)
        .map_err(|_| "The saved keyboard shortcut file is invalid.".to_string())?;
    saved
        .shortcut
        .as_deref()
        .map(Hotkey::parse)
        .transpose()
        .map_err(str::to_owned)
}

fn register_hotkey(id: i32, hotkey: Hotkey) -> Result<(), String> {
    let registered =
        unsafe { RegisterHotKey(null_mut(), id, hotkey.modifiers | MOD_NOREPEAT, hotkey.key) };
    if registered == 0 {
        // ERROR_HOTKEY_ALREADY_REGISTERED (1409) covers OS and app registrations.
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(1409) {
            return Err(format!(
                "{hotkey} is already in use. Choose a different shortcut."
            ));
        }
        return Err(format!("Windows could not register {hotkey}: {error}"));
    }
    Ok(())
}

fn unregister_hotkey(id: i32) {
    unsafe { UnregisterHotKey(null_mut(), id) };
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let is_middle_down = wparam == WM_MBUTTONDOWN as usize;
    if code == HC_ACTION as i32
        && lparam != 0
        && (is_middle_down || wparam == WM_MBUTTONUP as usize)
    {
        let consumed = HOOK_STATE.with(|hook_state| {
            let Some(state) = hook_state.get() else {
                return false;
            };
            if is_middle_down {
                if state.consume_middle_up.load(Ordering::Acquire) {
                    state.consumed_middle.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                let shift_held = unsafe {
                    GetAsyncKeyState(VK_LSHIFT as i32) < 0 || GetAsyncKeyState(VK_RSHIFT as i32) < 0
                };
                if shift_held {
                    state.consume_middle_up.store(true, Ordering::Release);
                    state.toggle_requests.fetch_add(1, Ordering::Relaxed);
                    state.consumed_middle.fetch_add(1, Ordering::Relaxed);
                    state.wake();
                    return true;
                }
            } else if state.consume_middle_up.swap(false, Ordering::AcqRel) {
                state.consumed_middle.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            state.passed_middle.fetch_add(1, Ordering::Relaxed);
            false
        });
        if consumed {
            return 1;
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

#[cfg(not(windows))]
compile_error!("global shortcut hooks are Windows-only");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_only_valid_keyboard_shortcuts_from_disk() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("darkboard-shortcut-{}-{stamp}", std::process::id()));
        let path = directory.join("show-hide-shortcut.json");

        assert_eq!(load_keyboard_shortcut(&path), Ok(None));
        let hotkey = Hotkey::parse("Ctrl+Shift+D").unwrap();
        settings::write_json_atomic(
            &path,
            &SavedKeyboardShortcut {
                shortcut: Some(hotkey.to_string()),
            },
        )
        .unwrap();
        let restored = load_keyboard_shortcut(&path);
        settings::write_json_atomic(&path, &SavedKeyboardShortcut { shortcut: None }).unwrap();
        let cleared = load_keyboard_shortcut(&path);
        std::fs::write(&path, r#"{"shortcut":"A"}"#).unwrap();
        let invalid = load_keyboard_shortcut(&path);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&directory).unwrap();

        assert_eq!(restored, Ok(Some(hotkey)));
        assert_eq!(cleared, Ok(None));
        assert!(invalid.is_err());
    }
}
