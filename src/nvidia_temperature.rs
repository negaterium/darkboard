//! Optional NVIDIA temperature and physical-memory telemetry via the installed NVML DLL.
//!
//! This module does not add a crate or ship a driver library. It loads `nvml.dll` only from
//! System32, initializes it on the telemetry worker thread, and keeps it loaded for that
//! worker's lifetime. HWiNFO remains the first-choice temperature source; NVML supplies
//! card-wide memory and a temperature fallback for NVIDIA adapters.

use std::{ffi::c_void, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
};

const NVML_SUCCESS: i32 = 0;
const NVML_GPU_TEMPERATURE_SENSOR: u32 = 0;
const MAX_ENUMERATED_DEVICES: u32 = 64;

type NvmlDevice = *mut c_void;
type NvmlInit = unsafe extern "system" fn() -> i32;
type NvmlShutdown = unsafe extern "system" fn() -> i32;
type NvmlGetCount = unsafe extern "system" fn(*mut u32) -> i32;
type NvmlGetHandleByIndex = unsafe extern "system" fn(u32, *mut NvmlDevice) -> i32;
type NvmlGetName = unsafe extern "system" fn(NvmlDevice, *mut i8, u32) -> i32;
type NvmlGetTemperature = unsafe extern "system" fn(NvmlDevice, u32, *mut u32) -> i32;
type NvmlGetMemoryInfo = unsafe extern "system" fn(NvmlDevice, *mut NvmlMemory) -> i32;

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvidiaGpuMemoryReading {
    pub name: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
}

struct NvmlLibrary(HMODULE);

impl NvmlLibrary {
    fn load() -> Option<Self> {
        let path: Vec<u16> = "nvml.dll".encode_utf16().chain(Some(0)).collect();
        let module =
            unsafe { LoadLibraryExW(path.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        (!module.is_null()).then_some(Self(module))
    }
}

impl Drop for NvmlLibrary {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}

/// Owns one NVML initialization on the telemetry worker thread.
pub struct NvidiaTemperatureReader {
    _library: NvmlLibrary,
    shutdown: NvmlShutdown,
    get_count: NvmlGetCount,
    get_handle_by_index: NvmlGetHandleByIndex,
    get_name: NvmlGetName,
    get_temperature: NvmlGetTemperature,
    get_memory_info: Option<NvmlGetMemoryInfo>,
}

impl NvidiaTemperatureReader {
    /// Load the system driver API and initialize it once. Missing drivers are normal.
    pub fn open() -> Option<Self> {
        let library = NvmlLibrary::load()?;
        let module = library.0;

        // NVML's exported C functions use the platform system ABI. Keep the declarations local
        // and resolve every required symbol before calling init so a partial DLL cannot leak an
        // initialized NVML context.
        macro_rules! resolve {
            ($name:literal, $signature:ty) => {{
                let symbol =
                    unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr().cast())? };
                unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $signature>(symbol)
                }
            }};
        }

        let init: NvmlInit = resolve!("nvmlInit_v2", NvmlInit);
        let shutdown: NvmlShutdown = resolve!("nvmlShutdown", NvmlShutdown);
        let get_count: NvmlGetCount = resolve!("nvmlDeviceGetCount_v2", NvmlGetCount);
        let get_handle_by_index: NvmlGetHandleByIndex =
            resolve!("nvmlDeviceGetHandleByIndex_v2", NvmlGetHandleByIndex);
        let get_name: NvmlGetName = resolve!("nvmlDeviceGetName", NvmlGetName);
        let get_temperature: NvmlGetTemperature =
            resolve!("nvmlDeviceGetTemperature", NvmlGetTemperature);
        // Keep temperature telemetry working with older or partial NVML DLLs that do not
        // export the memory query.
        let get_memory_info = unsafe {
            GetProcAddress(module, "nvmlDeviceGetMemoryInfo\0".as_ptr().cast()).map(|symbol| {
                std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    NvmlGetMemoryInfo,
                >(symbol)
            })
        };

        if unsafe { init() } != NVML_SUCCESS {
            return None;
        }

        Some(Self {
            _library: library,
            shutdown,
            get_count,
            get_handle_by_index,
            get_name,
            get_temperature,
            get_memory_info,
        })
    }

    /// Read card-wide dedicated memory, matching the selected DXGI adapter where possible.
    pub fn read_gpu_memory(&self, preferred_name: Option<&str>) -> Option<NvidiaGpuMemoryReading> {
        let get_memory_info = self.get_memory_info?;
        let mut count = 0;
        if unsafe { (self.get_count)(&mut count) } != NVML_SUCCESS || count == 0 {
            return None;
        }

        let preferred_name = preferred_name.filter(|name| !name.trim().is_empty());
        if preferred_name.is_none() && count != 1 {
            return None;
        }

        for index in 0..count.min(MAX_ENUMERATED_DEVICES) {
            let mut device = null_mut();
            if unsafe { (self.get_handle_by_index)(index, &mut device) } != NVML_SUCCESS
                || device.is_null()
            {
                continue;
            }

            let Some(name) = self.read_device_name(device) else {
                continue;
            };
            if preferred_name.is_some_and(|preferred| !adapter_names_match(preferred, &name)) {
                continue;
            }

            let mut memory = NvmlMemory::default();
            if unsafe { get_memory_info(device, &mut memory) } != NVML_SUCCESS
                || memory.total == 0
                || memory.free > memory.total
                || memory.used > memory.total
            {
                continue;
            }
            return Some(NvidiaGpuMemoryReading {
                name,
                total_bytes: memory.total,
                free_bytes: memory.free,
                used_bytes: memory.used,
            });
        }
        None
    }

    /// Return the primary adapter's die temperature, matching its DXGI name where available.
    pub fn read_gpu_temperature(&self, preferred_name: Option<&str>) -> Option<f32> {
        let mut count = 0;
        if unsafe { (self.get_count)(&mut count) } != NVML_SUCCESS || count == 0 {
            return None;
        }

        let preferred_name = preferred_name.filter(|name| !name.trim().is_empty());
        if preferred_name.is_none() && count != 1 {
            return None;
        }

        for index in 0..count.min(MAX_ENUMERATED_DEVICES) {
            let mut device = null_mut();
            if unsafe { (self.get_handle_by_index)(index, &mut device) } != NVML_SUCCESS
                || device.is_null()
            {
                continue;
            }

            if let Some(preferred) = preferred_name {
                let Some(name) = self.read_device_name(device) else {
                    continue;
                };
                if !adapter_names_match(preferred, &name) && count != 1 {
                    continue;
                }
            }

            let mut temperature_c = 0;
            if unsafe {
                (self.get_temperature)(device, NVML_GPU_TEMPERATURE_SENSOR, &mut temperature_c)
            } == NVML_SUCCESS
                && (1..=150).contains(&temperature_c)
            {
                return Some(temperature_c as f32);
            }
        }
        None
    }

    fn read_device_name(&self, device: NvmlDevice) -> Option<String> {
        let mut name = [0i8; 128];
        if unsafe { (self.get_name)(device, name.as_mut_ptr(), name.len() as u32) }
            != NVML_SUCCESS
        {
            return None;
        }
        let name_length = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name.len());
        let name_bytes =
            unsafe { std::slice::from_raw_parts(name.as_ptr().cast::<u8>(), name_length) };
        Some(String::from_utf8_lossy(name_bytes).into_owned())
    }
}

impl Drop for NvidiaTemperatureReader {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.shutdown)();
        }
    }
}

fn normalized_name(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn adapter_names_match(preferred: &str, candidate: &str) -> bool {
    let preferred = normalized_name(preferred);
    let candidate = normalized_name(candidate);
    !preferred.is_empty()
        && !candidate.is_empty()
        && (preferred.contains(&candidate) || candidate.contains(&preferred))
}

#[cfg(test)]
mod tests {
    use super::adapter_names_match;

    #[test]
    fn matches_nvidia_adapter_names_without_punctuation_or_case() {
        assert!(adapter_names_match(
            "NVIDIA GeForce RTX 5090",
            "NVIDIA GeForce RTX 5090"
        ));
        assert!(adapter_names_match(
            "NVIDIA GeForce RTX 5090 (Adapter 0)",
            "NVIDIA GeForce RTX 5090"
        ));
    }

    #[test]
    fn rejects_unrelated_or_empty_adapter_names() {
        assert!(!adapter_names_match(
            "NVIDIA GeForce RTX 5090",
            "AMD Radeon"
        ));
        assert!(!adapter_names_match("", "NVIDIA GeForce RTX 5090"));
    }
}
