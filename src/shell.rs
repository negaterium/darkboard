use std::{
    env,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0},
    System::Threading::{
        AttachThreadInput, CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentThreadId,
        INFINITE, OpenEventW, SetEvent, WaitForSingleObject,
    },
    UI::{
        Input::KeyboardAndMouse::SetFocus,
        WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SW_RESTORE,
            SetForegroundWindow, ShowWindow,
        },
    },
};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

const NAME_PREFIX: &str = "Local\\Darkboard-Rust";

pub enum Startup {
    Owner(ActivationOwner),
    Existing,
}

pub struct ActivationOwner {
    mutex: usize,
    event: usize,
    stop: Arc<AtomicBool>,
    listener: Option<thread::JoinHandle<Result<(), String>>>,
}

impl ActivationOwner {
    pub fn start_listener<F>(&mut self, on_activate: F) -> Result<(), String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        if self.listener.is_some() {
            return Err("activation listener already started".to_string());
        }

        let event = self.event;
        let stop = Arc::clone(&self.stop);
        let callback = Arc::new(on_activate);
        self.listener = Some(thread::spawn(move || {
            loop {
                let result = unsafe { WaitForSingleObject(event as _, INFINITE) };
                if result != WAIT_OBJECT_0 {
                    return Err(format!("WaitForSingleObject returned {result}"));
                }
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                callback();
            }
        }));
        Ok(())
    }
}

impl Drop for ActivationOwner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            SetEvent(self.event as _);
        }
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        unsafe {
            CloseHandle(self.event as _);
            CloseHandle(self.mutex as _);
        }
    }
}

pub fn acquire() -> Result<Startup, String> {
    let (mutex_name, event_name) = object_names();
    let mutex = unsafe { CreateMutexW(null_mut(), 0, mutex_name.as_ptr()) };
    if mutex.is_null() {
        return Err(last_error("CreateMutexW"));
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(mutex);
        }
        return Ok(Startup::Existing);
    }

    let event = unsafe { CreateEventW(null_mut(), 0, 0, event_name.as_ptr()) };
    if event.is_null() {
        let error = last_error("CreateEventW");
        unsafe {
            CloseHandle(mutex);
        }
        return Err(error);
    }
    Ok(Startup::Owner(ActivationOwner {
        mutex: mutex as usize,
        event: event as usize,
        stop: Arc::new(AtomicBool::new(false)),
        listener: None,
    }))
}

pub fn activate_existing() -> Result<(), String> {
    let (_, event_name) = object_names();
    for _ in 0..20 {
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr()) };
        if !event.is_null() {
            let result = unsafe { SetEvent(event) };
            unsafe {
                CloseHandle(event);
            }
            if result == 0 {
                return Err(last_error("SetEvent"));
            }
            return Ok(());
        }
        thread::sleep(std::time::Duration::from_millis(25));
    }
    Err(last_error("OpenEventW"))
}

pub fn native_window_handle(window: &slint::Window) -> Result<isize, String> {
    let window_handle = window.window_handle();
    let handle = window_handle
        .window_handle()
        .map_err(|error| format!("native window handle unavailable: {error}"))?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Ok(handle.hwnd.get()),
        other => Err(format!("unsupported native window handle: {other:?}")),
    }
}

pub fn foreground_window(window: &slint::Window) -> Result<bool, String> {
    let hwnd = native_window_handle(window)? as _;
    let current_thread = unsafe { GetCurrentThreadId() };
    let foreground = unsafe { GetForegroundWindow() };
    let mut foreground_process = 0;
    let foreground_thread = if foreground.is_null() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(foreground, &mut foreground_process) }
    };
    let attached = foreground_thread != 0
        && foreground_thread != current_thread
        && unsafe { AttachThreadInput(current_thread, foreground_thread, 1) != 0 };
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        BringWindowToTop(hwnd);
        let activated = SetForegroundWindow(hwnd) != 0;
        if activated {
            SetFocus(hwnd);
        }
        if attached {
            AttachThreadInput(current_thread, foreground_thread, 0);
        }
        Ok(activated)
    }
}

fn object_names() -> (Vec<u16>, Vec<u16>) {
    let user = env::var("USERNAME")
        .unwrap_or_else(|_| "unknown-user".to_string())
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let base = format!("{NAME_PREFIX}-{user}");
    (
        wide_name(&format!("{base}-mutex")),
        wide_name(&format!("{base}-activate")),
    )
}

fn wide_name(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_error(operation: &str) -> String {
    format!("{operation} failed: Win32 error {}", unsafe {
        GetLastError()
    })
}
