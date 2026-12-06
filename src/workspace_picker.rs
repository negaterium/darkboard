//! Small native folder chooser used by optional AI workspace fields.
//!
//! The dialog is opened only from an explicit user action. It returns a
//! verified directory and never changes process state or starts a provider.

use std::path::PathBuf;

#[cfg(windows)]
pub fn choose_workspace() -> Result<Option<PathBuf>, String> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{
        BFFM_INITIALIZED, BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
        ILFree, SHBrowseForFolderW, SHGetPathFromIDListW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };

    // A dedicated STA keeps the shell's modal loop off Slint's event thread.
    let result = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if result < 0 {
        return Err(format!(
            "Could not initialize the folder picker (0x{:08X})",
            result as u32
        ));
    }
    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _com = ComGuard;

    // The dashboard is topmost. Give the unowned dialog the same z-order so
    // it can receive input while the dashboard remains independently usable.
    unsafe extern "system" fn on_browse(hwnd: HWND, message: u32, _: LPARAM, _: LPARAM) -> i32 {
        if message == BFFM_INITIALIZED {
            unsafe {
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
        }
        0
    }

    let title: Vec<u16> = "Select AI workspace"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut display_name = [0u16; 260];
    let info = BROWSEINFOW {
        hwndOwner: std::ptr::null_mut(),
        pszDisplayName: display_name.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
        lpfn: Some(on_browse),
        ..Default::default()
    };
    // SAFETY: all pointers reference live, NUL-terminated buffers for the
    // duration of the synchronous shell dialog. The returned PIDL is freed
    // with the matching shell allocator before this function returns.
    let pidl = unsafe { SHBrowseForFolderW(&info) };
    if pidl.is_null() {
        return Ok(None);
    }
    let mut path = [0u16; 32_768];
    let result = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
    unsafe { ILFree(pidl) };
    if result == 0 {
        return Ok(None);
    }
    let length = path.iter().position(|value| *value == 0).unwrap_or(0);
    if length == 0 {
        return Ok(None);
    }
    let path = PathBuf::from(String::from_utf16_lossy(&path[..length]));
    Ok(path.is_dir().then_some(path))
}

#[cfg(not(windows))]
pub fn choose_workspace() -> Result<Option<PathBuf>, String> {
    Err("Folder selection is available on Windows.".into())
}
