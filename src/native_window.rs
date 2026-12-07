use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::Window;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, GetCursorPos, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST,
            IsIconic, IsWindow, IsWindowVisible, STYLESTRUCT, SWP_FRAMECHANGED, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WM_NCACTIVATE,
            WM_NCPAINT, WM_STYLECHANGING, WS_BORDER, WS_CAPTION, WS_EX_CLIENTEDGE,
            WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_EX_WINDOWEDGE,
        },
    },
};

use crate::geometry::Rect;

pub type NativeWindowHandle = isize;

#[cfg(feature = "ai-voice")]
pub use visibility::VisibilityWatch;

#[cfg(feature = "ai-voice")]
mod visibility {
    use super::{NativeWindowHandle, handle_is_visible, native_handle};
    use slint::Window;
    use std::{
        cell::Cell,
        panic::{AssertUnwindSafe, catch_unwind},
        rc::Rc,
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GWL_STYLE, SC_MINIMIZE, SIZE_MINIMIZED, SWP_HIDEWINDOW, WINDOWPOS, WM_NCDESTROY,
                WM_SHOWWINDOW, WM_SIZE, WM_STYLECHANGED, WM_SYSCOMMAND, WM_WINDOWPOSCHANGED,
                WM_WINDOWPOSCHANGING,
            },
        },
    };

    struct Observation {
        installed: Cell<bool>,
        lost: Cell<bool>,
        on_hidden: Box<dyn Fn()>,
    }

    /// One visible interval on the window's owning thread. Restore cannot
    /// clear an observed hide, minimize, or destruction.
    pub struct VisibilityWatch {
        handle: NativeWindowHandle,
        observation: Rc<Observation>,
    }

    impl VisibilityWatch {
        pub fn observe(window: &Window, on_hidden: Box<dyn Fn()>) -> Option<Self> {
            let watch = Self::attach(native_handle(window)?, on_hidden)?;
            watch.visible().then_some(watch)
        }

        fn attach(handle: NativeWindowHandle, on_hidden: Box<dyn Fn()>) -> Option<Self> {
            let observation = Rc::new(Observation {
                installed: Cell::new(true),
                lost: Cell::new(false),
                on_hidden,
            });
            let context = Rc::into_raw(Rc::clone(&observation)) as usize;
            // SAFETY: this is called on the HWND's owning thread. The subclass
            // keeps one strong reference until successful removal.
            if unsafe { SetWindowSubclass(handle as HWND, Some(subclass), context, context) } == 0 {
                drop(unsafe { Rc::from_raw(context as *const Observation) });
                return None;
            }
            Some(Self {
                handle,
                observation,
            })
        }

        pub fn visible(&self) -> bool {
            self.observation.installed.get()
                && !self.observation.lost.get()
                && handle_is_visible(self.handle)
        }
    }

    impl Drop for VisibilityWatch {
        fn drop(&mut self) {
            detach(self.handle as HWND, &self.observation);
        }
    }

    fn detach(hwnd: HWND, observation: &Rc<Observation>) {
        let context = Rc::as_ptr(observation);
        if observation.installed.get()
            && unsafe { RemoveWindowSubclass(hwnd, Some(subclass), context as usize) } != 0
        {
            observation.installed.set(false);
            // SAFETY: successful removal retires the native strong reference.
            drop(unsafe { Rc::from_raw(context) });
        }
    }

    unsafe extern "system" fn subclass(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        context: usize,
    ) -> LRESULT {
        let raw = context as *const Observation;
        // SAFETY: the installed subclass owns a strong reference. Keep an
        // additional reference across destruction and nested dispatch.
        let observation = unsafe {
            Rc::increment_strong_count(raw);
            Rc::from_raw(raw)
        };
        let lost = match message {
            WM_SHOWWINDOW => wparam == 0,
            WM_SYSCOMMAND => wparam & 0xfff0 == SC_MINIMIZE as usize,
            WM_SIZE => wparam == SIZE_MINIMIZED as usize,
            WM_STYLECHANGED => wparam as i32 == GWL_STYLE && !handle_is_visible(hwnd as isize),
            WM_WINDOWPOSCHANGING | WM_WINDOWPOSCHANGED => {
                // SAFETY: Windows passes a WINDOWPOS pointer for both messages.
                let hiding = unsafe { (lparam as *const WINDOWPOS).as_ref() }
                    .is_some_and(|position| position.flags & SWP_HIDEWINDOW != 0);
                hiding || (message == WM_WINDOWPOSCHANGED && !handle_is_visible(hwnd as isize))
            }
            WM_NCDESTROY => {
                detach(hwnd, &observation);
                true
            }
            _ => false,
        };
        if lost && !observation.lost.replace(true) {
            // Voice signals cancellation here. Slint presentation is deferred
            // to avoid reentering its callbacks from native window dispatch.
            let _ = catch_unwind(AssertUnwindSafe(|| (observation.on_hidden)()));
        }
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{
            iter::once,
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            ptr::null_mut,
        };
        use windows_sys::Win32::{
            Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, HWND_MESSAGE, IsIconic, IsWindowVisible,
                SHOW_WINDOW_CMD, SIZE_RESTORED, SW_HIDE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
                SWP_NOMOVE, SWP_NOSIZE, SendMessageW, ShowWindow, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
            },
        };

        struct TestWindow(HWND);

        impl TestWindow {
            fn open() -> Self {
                Self::create(HWND_MESSAGE, 0, 0)
            }

            fn open_top_level() -> Self {
                // Keep the fixture off-screen and out of the taskbar without
                // taking focus. Its Win32 visibility is still observable.
                let window = Self::create(
                    null_mut(),
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    WS_OVERLAPPEDWINDOW,
                );
                unsafe { ShowWindow(window.0, SW_SHOWNOACTIVATE) };
                window
            }

            fn create(parent: HWND, extended_style: u32, style: u32) -> Self {
                let name: Vec<_> = "STATIC".encode_utf16().chain(once(0)).collect();
                let hwnd = unsafe {
                    CreateWindowExW(
                        extended_style,
                        name.as_ptr(),
                        std::ptr::null(),
                        style,
                        -32000,
                        -32000,
                        120,
                        80,
                        parent,
                        null_mut(),
                        null_mut(),
                        std::ptr::null(),
                    )
                };
                assert!(
                    !hwnd.is_null(),
                    "CreateWindowExW failed: {}",
                    std::io::Error::last_os_error()
                );
                Self(hwnd)
            }
        }

        impl Drop for TestWindow {
            fn drop(&mut self) {
                assert_ne!(unsafe { DestroyWindow(self.0) }, 0);
            }
        }

        fn assert_show_window_cancels(command: SHOW_WINDOW_CMD, lost: impl FnOnce(HWND) -> bool) {
            let window = TestWindow::open_top_level();
            let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            assert!(
                !event.is_null(),
                "CreateEventW failed: {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: CreateEventW returned a new handle owned by this test.
            let cancellation = Rc::new(unsafe { OwnedHandle::from_raw_handle(event) });
            let signal = Rc::clone(&cancellation);
            let watch = VisibilityWatch::attach(
                window.0 as isize,
                Box::new(move || {
                    // Capture uses a manual-reset event for the same signal.
                    unsafe { SetEvent(signal.as_raw_handle()) };
                }),
            )
            .expect("install the production visibility subclass");
            let cancellation_status =
                || unsafe { WaitForSingleObject(cancellation.as_raw_handle(), 0) };
            assert!(watch.visible(), "the test window must start visible");
            assert_eq!(cancellation_status(), WAIT_TIMEOUT);

            unsafe { ShowWindow(window.0, command) };
            let native_visibility_lost = lost(window.0);
            let before_restore = cancellation_status();
            unsafe { ShowWindow(window.0, SW_SHOWNOACTIVATE) };

            assert!(
                native_visibility_lost,
                "Win32 did not hide or minimize the window"
            );
            assert_eq!(
                before_restore, WAIT_OBJECT_0,
                "cancellation must be synchronous"
            );
            assert!(
                handle_is_visible(window.0 as isize),
                "Win32 did not restore the window"
            );
            assert!(
                !watch.visible(),
                "the watch must retain the visibility loss"
            );
            assert_eq!(cancellation_status(), WAIT_OBJECT_0);
        }

        #[test]
        fn ai_voice_native_show_window_hide_cancels_through_restore() {
            assert_show_window_cancels(SW_HIDE, |hwnd| unsafe { IsWindowVisible(hwnd) == 0 });
        }

        #[test]
        fn ai_voice_native_show_window_minimize_cancels_through_restore() {
            assert_show_window_cancels(SW_SHOWMINNOACTIVE, |hwnd| unsafe { IsIconic(hwnd) != 0 });
        }

        #[test]
        fn ai_voice_native_hide_and_minimize_latch_before_restore() {
            let window = TestWindow::open();
            let position = WINDOWPOS {
                hwnd: window.0,
                flags: SWP_HIDEWINDOW | SWP_NOSIZE | SWP_NOMOVE,
                ..Default::default()
            };
            for (message, value, data) in [
                (WM_SIZE, SIZE_MINIMIZED as usize, 0),
                (WM_SHOWWINDOW, 0, 0),
                (
                    WM_WINDOWPOSCHANGING,
                    0,
                    std::ptr::from_ref(&position) as isize,
                ),
            ] {
                let hidden = Rc::new(Cell::new(0));
                let hits = Rc::clone(&hidden);
                let watch = VisibilityWatch::attach(
                    window.0 as isize,
                    Box::new(move || {
                        hits.set(hits.get() + 1);
                    }),
                )
                .unwrap();
                unsafe { SendMessageW(window.0, message, value, data) };
                assert_eq!(hidden.get(), 1);
                unsafe { SendMessageW(window.0, WM_SIZE, SIZE_RESTORED as usize, 0) };
                assert!(watch.observation.lost.get());
                drop(watch);
                unsafe { SendMessageW(window.0, WM_SHOWWINDOW, 0, 0) };
                assert_eq!(hidden.get(), 1);
            }
        }

        #[test]
        fn ai_voice_native_destruction_cancels_and_retires_subclass() {
            let window = TestWindow::open();
            let lost = Rc::new(Cell::new(false));
            let notified = Rc::clone(&lost);
            let watch = VisibilityWatch::attach(
                window.0 as isize,
                Box::new(move || {
                    notified.set(true);
                }),
            )
            .unwrap();
            drop(window);
            assert!(lost.get());
            assert!(!watch.observation.installed.get());
            assert_eq!(Rc::strong_count(&watch.observation), 1);
        }
    }
}

const FRAME_STYLES: u32 = WS_CAPTION | WS_BORDER;
const FRAME_EDGE_STYLES: u32 = WS_EX_CLIENTEDGE | WS_EX_WINDOWEDGE;

// A focus change can repaint a classic non-client caption even when Slint owns the frame.
// Let the existing window procedure process activation, but suppress that native repaint.
unsafe extern "system" fn frameless_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if unsafe { IsIconic(hwnd) } == 0 {
        if message == WM_NCACTIVATE {
            return unsafe { DefSubclassProc(hwnd, message, wparam, -1) };
        }
        if message == WM_NCPAINT {
            return 0;
        }
    }
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if message == WM_STYLECHANGING && lparam != 0 {
        // Winit can reapply styles during a resize or DPI change. Filter only the
        // frame and activation flags that Darkboard owns.
        let style = unsafe { &mut *(lparam as *mut STYLESTRUCT) };
        match wparam as i32 {
            GWL_STYLE => style.styleNew &= !FRAME_STYLES,
            GWL_EXSTYLE => style.styleNew &= !(FRAME_EDGE_STYLES | WS_EX_NOACTIVATE),
            _ => {}
        }
    }
    result
}

pub fn prepare_dashboard_window(handle: NativeWindowHandle) {
    unsafe { SetWindowSubclass(handle as _, Some(frameless_subclass), 0x4442, 0) };
    ensure_frameless(handle);
    ensure_activatable(handle);
    if handle_is_visible(handle) {
        ensure_topmost(handle);
    }
}

/// Strip the native caption and border while preserving resize and system-menu styles.
///
/// The edge styles are cleared alongside the caption: Windows draws a light 3D edge for
/// `WS_EX_WINDOWEDGE`/`WS_EX_CLIENTEDGE` even without `WS_CAPTION`, which reads as a white title
/// bar on a frameless window.
fn ensure_frameless(handle: NativeWindowHandle) -> bool {
    let hwnd = handle as _;
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if style & FRAME_STYLES == 0 && ex_style & FRAME_EDGE_STYLES == 0 {
        return true;
    }

    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, (style & !FRAME_STYLES) as isize);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex_style & !FRAME_EDGE_STYLES) as isize);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        ) != 0
    }
}

/// Put the dashboard in Windows' topmost z-order band without activating it.
fn ensure_topmost(handle: NativeWindowHandle) -> bool {
    let hwnd = handle as _;
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if ex_style & WS_EX_TOPMOST != 0 {
        return true;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) != 0
    }
}

/// Allow the dashboard to regain keyboard focus when the user clicks it.
pub fn ensure_activatable(handle: NativeWindowHandle) -> bool {
    let hwnd = handle as _;
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if style & WS_EX_NOACTIVATE == 0 {
        return true;
    }
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (style & !WS_EX_NOACTIVATE) as isize);
        GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE == 0
    }
}

pub fn window_rect(handle: NativeWindowHandle) -> Option<Rect> {
    let mut rect = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let result = unsafe { GetWindowRect(handle as _, &mut rect) };
    (result != 0).then(|| Rect::from_edges(rect.left, rect.top, rect.right, rect.bottom))
}

pub fn work_area(handle: NativeWindowHandle) -> Option<Rect> {
    let monitor = unsafe { MonitorFromWindow(handle as _, MONITOR_DEFAULTTONEAREST) };
    work_area_for_monitor(monitor)
}

fn work_area_for_monitor(monitor: windows_sys::Win32::Graphics::Gdi::HMONITOR) -> Option<Rect> {
    if monitor.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        rcMonitor: windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rcWork: windows_sys::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dwFlags: 0,
    };
    let result = unsafe { GetMonitorInfoW(monitor, &mut info) };
    (result != 0).then(|| {
        Rect::from_edges(
            info.rcWork.left,
            info.rcWork.top,
            info.rcWork.right,
            info.rcWork.bottom,
        )
    })
}

/// Center the current window on the monitor containing the cursor.
///
/// This is intentionally a single bounded `SetWindowPos` operation with no activation or z-order
/// change. The caller decides when a shortcut should move the dashboard; the native helper only
/// supplies the cursor-monitor geometry policy.
pub fn move_to_cursor_monitor(handle: NativeWindowHandle) -> bool {
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return false;
    }
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let Some(work_area) = work_area_for_monitor(monitor) else {
        return false;
    };
    let Some(rect) = window_rect(handle) else {
        return false;
    };
    let target = crate::geometry::centered_in_work_area(rect.width, rect.height, work_area);
    if target == rect {
        return false;
    }
    unsafe {
        SetWindowPos(
            handle as _,
            std::ptr::null_mut(),
            target.x,
            target.y,
            target.width.min(i32::MAX as u32) as i32,
            target.height.min(i32::MAX as u32) as i32,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    true
}

pub fn dpi(handle: NativeWindowHandle) -> Option<u32> {
    let value = unsafe { GetDpiForWindow(handle as _) };
    (value != 0).then_some(value)
}

/// Move an off-screen/restored window back into the nearest monitor work area.
///
/// The current size is preserved when it fits. If the window is larger than the work area, the
/// geometry policy reduces it before positioning. No activation or z-order change is requested.
pub fn clamp_to_work_area(handle: NativeWindowHandle) -> bool {
    let Some(rect) = window_rect(handle) else {
        return false;
    };
    let Some(work_area) = work_area(handle) else {
        return false;
    };
    let clamped = crate::geometry::clamp_to_work_area(rect, work_area);
    if rect == clamped {
        return false;
    }
    unsafe {
        SetWindowPos(
            handle as _,
            std::ptr::null_mut(),
            clamped.x,
            clamped.y,
            clamped.width.min(i32::MAX as u32) as i32,
            clamped.height.min(i32::MAX as u32) as i32,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    true
}

pub fn native_handle(window: &Window) -> Option<NativeWindowHandle> {
    let window_handle = window.window_handle();
    let Ok(window_handle) = window_handle.window_handle() else {
        return None;
    };
    match window_handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// Return the operating system's visibility state for a Slint window.
///
/// Slint's logical visibility flag does not necessarily observe a native `ShowWindow` call.
/// Providers need the OS state so tray/native hides pause work even when the window manager
/// changes visibility outside Slint's `Window::hide` method.
pub fn is_visible(window: &Window, handle: Option<NativeWindowHandle>) -> bool {
    current_handle(window, handle).map_or_else(|| window.is_visible(), handle_is_visible)
}

fn current_handle(
    window: &Window,
    last_handle: Option<NativeWindowHandle>,
) -> Option<NativeWindowHandle> {
    native_handle(window)
        .or_else(|| last_handle.filter(|handle| unsafe { IsWindow(*handle as _) != 0 }))
}

fn handle_is_visible(handle: NativeWindowHandle) -> bool {
    unsafe { IsWindowVisible(handle as _) != 0 && IsIconic(handle as _) == 0 }
}

/// Track the dashboard HWND and native visibility for all providers.
#[derive(Default)]
pub struct DashboardWindow {
    handle: Option<NativeWindowHandle>,
    visible: bool,
}

impl DashboardWindow {
    pub fn synchronize(&mut self, window: &Window, published_visible: bool) -> bool {
        let handle = current_handle(window, self.handle);
        let visible = handle.is_some_and(handle_is_visible);
        let revealed = visible && !self.visible;
        if (handle != self.handle || revealed)
            && let Some(handle) = handle
        {
            prepare_dashboard_window(handle);
        }
        // A native hide can leave Slint's logical state unchanged. Keep the existing
        // HWND for native callers, then republish accessibility on the reveal edge.
        if revealed && !published_visible {
            let _ = window.show();
            window.request_redraw();
        }
        self.handle = handle;
        self.visible = visible;
        visible
    }
}
