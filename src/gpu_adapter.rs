#![cfg(windows)]

//! Adapter-wide GPU identity and video-memory telemetry.
//!
//! DXGI exposes one stable adapter identity (LUID plus PCI-style identifiers) and
//! one memory-budget view per adapter. The sampler keeps this work off the UI
//! thread and refreshes it at the same two-second cadence as the expensive GPU
//! utilization query.

use std::sync::Arc;

use windows::{
    Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_REMOTE, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_ERROR_NOT_FOUND, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
        DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter1, IDXGIAdapter3, IDXGIAdapter4, IDXGIFactory1,
    },
    core::Interface,
};

use crate::system_telemetry::{ReadingStatus, TelemetryError, TelemetrySource};

const MAX_ADAPTERS: u32 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuAdapterId {
    /// DXGI's LUID, represented as an unsigned 64-bit value without losing the high-part bits.
    pub luid: u64,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsystem_id: u32,
    pub revision: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuMemoryReading {
    pub status: ReadingStatus,
    pub budget_bytes: Option<u64>,
    pub current_usage_bytes: Option<u64>,
    pub available_for_reservation_bytes: Option<u64>,
    pub current_reservation_bytes: Option<u64>,
    pub error: Option<TelemetryError>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuAdapterReading {
    pub id: GpuAdapterId,
    pub name: Arc<str>,
    pub is_software: bool,
    pub is_remote: bool,
    pub dedicated_video_memory_bytes: u64,
    pub dedicated_system_memory_bytes: u64,
    pub shared_system_memory_bytes: u64,
    pub local_memory: GpuMemoryReading,
    pub non_local_memory: GpuMemoryReading,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuAdapterSnapshot {
    pub status: ReadingStatus,
    pub adapters: Arc<[GpuAdapterReading]>,
    pub error: Option<TelemetryError>,
}

impl Default for GpuAdapterSnapshot {
    fn default() -> Self {
        Self {
            status: ReadingStatus::Unavailable,
            adapters: Arc::from([]),
            error: None,
        }
    }
}

#[derive(Default)]
pub struct GpuAdapterSampler {
    polls_since_collect: u8,
    last_snapshot: Option<GpuAdapterSnapshot>,
}

impl GpuAdapterSampler {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn sample(&mut self) -> GpuAdapterSnapshot {
        if let Some(last_snapshot) = self.last_snapshot.as_ref()
            && self.polls_since_collect < 1
        {
            self.polls_since_collect += 1;
            return last_snapshot.clone();
        }
        self.polls_since_collect = 0;

        let snapshot = match enumerate_gpu_adapters() {
            Ok(adapters) if adapters.is_empty() => GpuAdapterSnapshot {
                status: ReadingStatus::Unavailable,
                adapters: Arc::from([]),
                error: Some(TelemetryError::Win32 {
                    source: TelemetrySource::Gpu,
                    code: DXGI_ERROR_NOT_FOUND.0 as u32,
                }),
            },
            Ok(adapters) => GpuAdapterSnapshot {
                status: ReadingStatus::Fresh,
                adapters: Arc::from(adapters),
                error: None,
            },
            Err(error) => GpuAdapterSnapshot {
                status: status_for_error(error),
                adapters: Arc::from([]),
                error: Some(error),
            },
        };
        self.last_snapshot = Some(snapshot.clone());
        snapshot
    }
}

// Windows graphics kernel performance data, queried for the same adapter as the UI.
// An unsupported driver or an invalid reading is simply unavailable.
#[repr(C)]
struct KmtLuid { low: u32, high: i32 }
#[repr(C)]
struct KmtOpen { luid: KmtLuid, handle: u32 }
#[repr(C)]
struct KmtClose { handle: u32 }
#[repr(C)]
struct KmtQuery { handle: u32, kind: u32, data: *mut std::ffi::c_void, size: u32 }
#[repr(C)]
#[derive(Default)]
struct KmtPerfData {
    physical_adapter_index: u32,
    memory_frequency: u64,
    max_memory_frequency: u64,
    max_memory_frequency_oc: u64,
    memory_bandwidth: u64,
    pcie_bandwidth: u64,
    fan_rpm: u32,
    power: u32,
    temperature: u32,
    power_state_override: u8,
}
#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTOpenAdapterFromLuid(open: *mut KmtOpen) -> i32;
    fn D3DKMTQueryAdapterInfo(query: *const KmtQuery) -> i32;
    fn D3DKMTCloseAdapter(close: *const KmtClose) -> i32;
}

pub fn native_gpu_temperature(luid: u64) -> Option<f32> {
    let mut open = KmtOpen {
        luid: KmtLuid { low: luid as u32, high: (luid >> 32) as i32 },
        handle: 0,
    };
    if unsafe { D3DKMTOpenAdapterFromLuid(&mut open) } < 0 || open.handle == 0 {
        return None;
    }
    let mut data = KmtPerfData::default();
    let query = KmtQuery {
        handle: open.handle,
        kind: 62, // KMTQAITYPE_ADAPTERPERFDATA
        data: (&mut data as *mut KmtPerfData).cast(),
        size: std::mem::size_of::<KmtPerfData>() as u32,
    };
    let status = unsafe { D3DKMTQueryAdapterInfo(&query) };
    unsafe { D3DKMTCloseAdapter(&KmtClose { handle: open.handle }); }
    if status < 0 || !(10..1500).contains(&data.temperature) {
        return None;
    }
    Some(data.temperature as f32 / 10.0)
}
/// Enumerate all visible DXGI adapters without filtering out software or remote devices.
///
/// The caller decides whether a software/remote adapter should be shown. Keeping the complete
/// set here prevents a multi-adapter machine from silently losing identity or memory data.
pub fn enumerate_gpu_adapters() -> Result<Vec<GpuAdapterReading>, TelemetryError> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(dxgi_error)?;
    let mut adapters = Vec::new();

    for index in 0..MAX_ADAPTERS {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(dxgi_error(error)),
        };
        adapters.push(read_adapter(adapter)?);
    }

    Ok(adapters)
}

fn read_adapter(adapter: IDXGIAdapter1) -> Result<GpuAdapterReading, TelemetryError> {
    let base = unsafe { adapter.GetDesc1() }.map_err(dxgi_error)?;
    let modern = adapter
        .cast::<IDXGIAdapter4>()
        .ok()
        .and_then(|adapter| unsafe { adapter.GetDesc3().ok() });

    let (
        description,
        vendor_id,
        device_id,
        subsystem_id,
        revision,
        dedicated_video_memory_bytes,
        dedicated_system_memory_bytes,
        shared_system_memory_bytes,
        luid,
        flags,
    ) = modern
        .as_ref()
        .map(|desc| {
            (
                &desc.Description,
                desc.VendorId,
                desc.DeviceId,
                desc.SubSysId,
                desc.Revision,
                desc.DedicatedVideoMemory as u64,
                desc.DedicatedSystemMemory as u64,
                desc.SharedSystemMemory as u64,
                desc.AdapterLuid,
                desc.Flags.0 as u32,
            )
        })
        .unwrap_or((
            &base.Description,
            base.VendorId,
            base.DeviceId,
            base.SubSysId,
            base.Revision,
            base.DedicatedVideoMemory as u64,
            base.DedicatedSystemMemory as u64,
            base.SharedSystemMemory as u64,
            base.AdapterLuid,
            base.Flags,
        ));

    let adapter_id = GpuAdapterId {
        luid: luid_key(luid.LowPart, luid.HighPart),
        vendor_id,
        device_id,
        subsystem_id,
        revision,
    };
    let adapter3 = adapter.cast::<IDXGIAdapter3>().ok();
    let local_memory = adapter3
        .as_ref()
        .map(|adapter| query_memory(adapter, DXGI_MEMORY_SEGMENT_GROUP_LOCAL))
        .unwrap_or_else(|| unavailable_memory(None));
    let non_local_memory = adapter3
        .as_ref()
        .map(|adapter| query_memory(adapter, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL))
        .unwrap_or_else(|| unavailable_memory(None));

    Ok(GpuAdapterReading {
        id: adapter_id,
        name: Arc::from(utf16_string(description)),
        is_software: flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
        is_remote: flags & DXGI_ADAPTER_FLAG_REMOTE.0 as u32 != 0,
        dedicated_video_memory_bytes,
        dedicated_system_memory_bytes,
        shared_system_memory_bytes,
        local_memory,
        non_local_memory,
    })
}

fn query_memory(
    adapter: &IDXGIAdapter3,
    segment: windows::Win32::Graphics::Dxgi::DXGI_MEMORY_SEGMENT_GROUP,
) -> GpuMemoryReading {
    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    match unsafe { adapter.QueryVideoMemoryInfo(0, segment, &mut info) } {
        Ok(()) => GpuMemoryReading {
            status: ReadingStatus::Fresh,
            budget_bytes: Some(info.Budget),
            current_usage_bytes: Some(info.CurrentUsage),
            available_for_reservation_bytes: Some(info.AvailableForReservation),
            current_reservation_bytes: Some(info.CurrentReservation),
            error: None,
        },
        Err(error) => unavailable_memory(Some(dxgi_error(error))),
    }
}

fn unavailable_memory(error: Option<TelemetryError>) -> GpuMemoryReading {
    GpuMemoryReading {
        status: ReadingStatus::Unavailable,
        budget_bytes: None,
        current_usage_bytes: None,
        available_for_reservation_bytes: None,
        current_reservation_bytes: None,
        error,
    }
}

fn dxgi_error(error: windows::core::Error) -> TelemetryError {
    TelemetryError::Win32 {
        source: TelemetrySource::Gpu,
        code: error.code().0 as u32,
    }
}

fn status_for_error(error: TelemetryError) -> ReadingStatus {
    match error {
        TelemetryError::Win32 { .. } => ReadingStatus::Unavailable,
        TelemetryError::CounterReset(_) => ReadingStatus::Reset,
        TelemetryError::InvalidCounter(_) | TelemetryError::InvalidCapacity(_) => {
            ReadingStatus::Malformed
        }
    }
}

fn utf16_string(value: &[u16]) -> String {
    let length = value
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..length])
}

fn luid_key(low: u32, high: i32) -> u64 {
    ((high as u32 as u64) << 32) | low as u64
}

#[cfg(test)]
mod tests {
    use super::{GpuAdapterSampler, luid_key, utf16_string};

    #[test]
    fn luid_key_preserves_both_halves() {
        assert_eq!(luid_key(0x89ab_cdef, -0x1020_3041), 0xefdf_cfbf_89ab_cdef);
    }

    #[test]
    fn utf16_description_stops_at_first_nul() {
        assert_eq!(
            utf16_string(&[b'G' as u16, b'P' as u16, 0, b'X' as u16]),
            "GP"
        );
    }

    #[test]
    fn sampler_starts_without_fabricating_an_adapter() {
        let sampler = GpuAdapterSampler::default();
        assert!(sampler.last_snapshot.is_none());
    }
}
