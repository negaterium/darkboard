//! Shared ownership and string primitives for the live WinHTTP transports.

#[cfg(any(feature = "weather-live", all(windows, feature = "lab-live")))]
use windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle;

pub(super) fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(any(feature = "weather-live", all(windows, feature = "lab-live")))]
pub(super) struct Handle(pub(super) *mut core::ffi::c_void);

#[cfg(any(feature = "weather-live", all(windows, feature = "lab-live")))]
impl Handle {
    pub(super) fn is_null(&self) -> bool {
        self.0.is_null()
    }
}

#[cfg(any(feature = "weather-live", all(windows, feature = "lab-live")))]
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle is owned by this RAII wrapper and is closed at
            // most once.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::wide;

    #[test]
    fn wide_adds_a_single_nul_terminator() {
        assert_eq!(wide("GET"), [b'G' as u16, b'E' as u16, b'T' as u16, 0]);
        assert_eq!(wide("é"), [0x00e9, 0]);
    }
}
