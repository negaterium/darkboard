//! Native JSON file picker used by Preferences import/export.

use std::path::PathBuf;

#[derive(Clone, Copy)]
pub enum SettingsFileAction {
    Import,
    Export,
}

pub fn choose_settings_file(action: SettingsFileAction) -> Result<Option<PathBuf>, String> {
    choose_json_file(action, "Darkboard preferences", "Darkboard-settings.json")
}

pub fn choose_home_lab_config_file(
    action: SettingsFileAction,
) -> Result<Option<PathBuf>, String> {
    choose_json_file(action, "Home Lab configuration", "home-lab.json")
}

#[cfg(all(windows, feature = "home-platform"))]
fn choose_json_file(
    action: SettingsFileAction,
    purpose: &str,
    default_name: &str,
) -> Result<Option<PathBuf>, String> {
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        },
        UI::{
            Controls::Dialogs::{
                CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_ENABLEHOOK,
                OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
                OFN_PATHMUSTEXIST, OPENFILENAMEW,
            },
            WindowsAndMessaging::{
                HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WM_INITDIALOG,
            },
        },
    };

    let initialized = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    if initialized < 0 {
        return Err(format!(
            "Could not initialize the JSON file picker (0x{:08X}).",
            initialized as u32
        ));
    }
    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _com = ComGuard;

    unsafe extern "system" fn make_dialog_topmost(
        hwnd: HWND,
        message: u32,
        _: WPARAM,
        _: LPARAM,
    ) -> usize {
        if message == WM_INITDIALOG {
            unsafe {
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            }
        }
        0
    }

    let purpose_filter = format!("{purpose} (*.json)");
    let filter_parts = [
        purpose_filter.as_str(),
        "*.json",
        "JSON files (*.json)",
        "*.json",
        "All files (*.*)",
        "*.*",
    ];
    let filter: Vec<u16> = filter_parts
        .iter()
        .flat_map(|part| part.encode_utf16().chain(std::iter::once(0)))
        .chain(std::iter::once(0))
        .collect();
    let title_text = match action {
        SettingsFileAction::Import => format!("Import {purpose}"),
        SettingsFileAction::Export => format!("Export {purpose}"),
    };
    let title: Vec<u16> = title_text.encode_utf16().chain(std::iter::once(0)).collect();
    let extension: Vec<u16> = "json".encode_utf16().chain(std::iter::once(0)).collect();
    let mut selected_path = vec![0u16; 32_768];
    if matches!(action, SettingsFileAction::Export) {
        let default_name: Vec<u16> = default_name.encode_utf16().collect();
        selected_path[..default_name.len()].copy_from_slice(&default_name);
    }

    let flags = OFN_EXPLORER
        | OFN_PATHMUSTEXIST
        | OFN_NOCHANGEDIR
        | OFN_ENABLEHOOK
        | match action {
            SettingsFileAction::Import => OFN_FILEMUSTEXIST,
            SettingsFileAction::Export => OFN_OVERWRITEPROMPT,
        };
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: std::ptr::null_mut(),
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: selected_path.as_mut_ptr(),
        nMaxFile: selected_path.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: flags,
        lpstrDefExt: extension.as_ptr(),
        lpfnHook: Some(make_dialog_topmost),
        ..Default::default()
    };

    let selected = unsafe {
        match action {
            SettingsFileAction::Import => GetOpenFileNameW(&mut dialog),
            SettingsFileAction::Export => GetSaveFileNameW(&mut dialog),
        }
    };
    if selected == 0 {
        let error = unsafe { CommDlgExtendedError() };
        return if error == 0 {
            Ok(None)
        } else {
            Err(format!("The JSON file picker failed (0x{error:08X})."))
        };
    }

    let length = selected_path
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(selected_path.len());
    if length == 0 {
        return Err("The selected path is empty.".into());
    }
    Ok(Some(PathBuf::from(String::from_utf16_lossy(
        &selected_path[..length],
    ))))
}

#[cfg(not(all(windows, feature = "home-platform")))]
fn choose_json_file(
    _: SettingsFileAction,
    _: &str,
    _: &str,
) -> Result<Option<PathBuf>, String> {
    Err("JSON file selection is available in the Windows desktop build.".into())
}
