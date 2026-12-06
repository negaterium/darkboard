#![cfg(windows)]

use std::{ffi::c_void, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::GetLastError,
    System::{
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW,
            OpenInputDesktop, UOI_NAME,
        },
        Threading::GetCurrentThreadId,
    },
};

/// Read the name of the desktop currently receiving interactive input.
///
/// This reports the current input desktop for diagnostics. Global hooks must validate their
/// own thread desktop instead, because a secure desktop can temporarily receive input while the
/// application thread remains attached to `Default`.
pub fn input_desktop_name() -> Result<String, String> {
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return Err(format!(
            "OpenInputDesktop failed: {}",
            std::io::Error::from_raw_os_error(unsafe { GetLastError() as i32 })
        ));
    }

    let result = read_name(desktop);
    unsafe {
        CloseDesktop(desktop);
    }
    result
}

fn read_name(
    desktop: windows_sys::Win32::System::StationsAndDesktops::HDESK,
) -> Result<String, String> {
    let mut required_bytes = 0_u32;
    unsafe {
        let _ = GetUserObjectInformationW(desktop, UOI_NAME, null_mut(), 0, &mut required_bytes);
    }
    if required_bytes == 0 {
        return Err(format!(
            "GetUserObjectInformationW size query failed: {}",
            std::io::Error::from_raw_os_error(unsafe { GetLastError() as i32 })
        ));
    }

    let units = (required_bytes as usize).div_ceil(std::mem::size_of::<u16>());
    let mut buffer = vec![0_u16; units.max(1)];
    let mut written_bytes = 0_u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            buffer.as_mut_ptr().cast::<c_void>(),
            (buffer.len() * std::mem::size_of::<u16>()) as u32,
            &mut written_bytes,
        )
    };
    if ok == 0 {
        return Err(format!(
            "GetUserObjectInformationW failed: {}",
            std::io::Error::from_raw_os_error(unsafe { GetLastError() as i32 })
        ));
    }

    let end = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..end]))
}

/// Read the desktop assigned to the calling thread. Global low-level hooks are scoped to this
/// desktop, so this is the correct boundary for deciding whether the hook can be installed.
pub fn current_thread_desktop_name() -> Result<String, String> {
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    if desktop.is_null() {
        return Err(format!(
            "GetThreadDesktop failed: {}",
            std::io::Error::from_raw_os_error(unsafe { GetLastError() as i32 })
        ));
    }
    read_name(desktop)
}

pub fn is_default_input_desktop() -> Result<bool, String> {
    Ok(input_desktop_name()?.eq_ignore_ascii_case("Default"))
}
