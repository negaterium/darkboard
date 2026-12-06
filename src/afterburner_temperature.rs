//! Read-only MSI Afterburner hardware-monitoring shared-memory adapter.
//!
//! The layout and source IDs match the installed MSI Afterburner SDK's
//! `MAHMSharedMemory.h` and `MAHMSharedMemorySample`. The adapter only opens an existing mapping;
//! it never starts Afterburner or writes to the mapping.

pub const HEADER_SIZE: usize = 32;
const ENTRY_DATA_OFFSET: usize = 5 * 260;
const ENTRY_GPU_OFFSET: usize = ENTRY_DATA_OFFSET + 4 * 4;
const ENTRY_SOURCE_ID_OFFSET: usize = ENTRY_GPU_OFFSET + 4;
const MIN_ENTRY_SIZE: u32 = (ENTRY_SOURCE_ID_OFFSET + 4) as u32;
const MAX_MAPPING_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRY_COUNT: u32 = 4_096;
const MAX_GPU_COUNT: u32 = 128;
const MAX_AGE_SECONDS: i64 = 30;
const FUTURE_SKEW_SECONDS: i64 = 5;
// The SDK's C multi-character signature `'MAHM'` is stored little-endian as `MHAM` bytes.
const SIGNATURE: u32 = u32::from_le_bytes(*b"MHAM");
const VERSION_2_MAJOR: u32 = 0x0002_0000;
const CPU_TEMPERATURE_SOURCE_ID: u32 = 0x0000_0080;
const GLOBAL_SOURCE_GPU_INDEX: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Header {
    header_size: u32,
    entry_count: u32,
    entry_size: u32,
    timestamp: i32,
    gpu_count: u32,
    gpu_entry_size: u32,
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn read_f32(data: &[u8], offset: usize) -> Option<f32> {
    Some(f32::from_le_bytes(
        data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn parse_header(data: &[u8], now_secs: i64) -> Option<Header> {
    if data.len() < HEADER_SIZE || read_u32(data, 0)? != SIGNATURE {
        return None;
    }
    let version = read_u32(data, 4)?;
    if version & 0xffff_0000 != VERSION_2_MAJOR {
        return None;
    }
    let header = Header {
        header_size: read_u32(data, 8)?,
        entry_count: read_u32(data, 12)?,
        entry_size: read_u32(data, 16)?,
        timestamp: i32::from_le_bytes(data.get(20..24)?.try_into().ok()?),
        gpu_count: read_u32(data, 24)?,
        gpu_entry_size: read_u32(data, 28)?,
    };
    let timestamp = i64::from(header.timestamp);
    if timestamp <= 0
        || timestamp > now_secs.saturating_add(FUTURE_SKEW_SECONDS)
        || now_secs.saturating_sub(timestamp) > MAX_AGE_SECONDS
        || header.header_size < HEADER_SIZE as u32
        || header.header_size > 4_096
        || !(1..=MAX_ENTRY_COUNT).contains(&header.entry_count)
        || header.entry_size < MIN_ENTRY_SIZE
        || header.entry_size > 8_192
        || header.gpu_count > MAX_GPU_COUNT
        || (header.gpu_count > 0 && header.gpu_entry_size < 1_304)
        || header.gpu_entry_size > 8_192
    {
        return None;
    }
    Some(header)
}

/// Return the full mapping size after validating a fresh v2 header and bounded array layout.
pub fn mapping_length(header_bytes: &[u8], now_secs: i64) -> Option<usize> {
    let header = parse_header(header_bytes, now_secs)?;
    let entries_end = usize::try_from(header.header_size).ok()?.checked_add(
        usize::try_from(header.entry_size)
            .ok()?
            .checked_mul(usize::try_from(header.entry_count).ok()?)?,
    )?;
    let mapping_length = entries_end.checked_add(
        usize::try_from(header.gpu_entry_size)
            .ok()?
            .checked_mul(usize::try_from(header.gpu_count).ok()?)?,
    )?;
    (mapping_length <= MAX_MAPPING_BYTES).then_some(mapping_length)
}

/// Parse the fresh global CPU-temperature source (`0x80`) from an MSI Afterburner v2 mapping.
pub fn parse_cpu_temperature(data: &[u8], now_secs: i64) -> Option<f32> {
    let header = parse_header(data, now_secs)?;
    let total_length = mapping_length(data, now_secs)?;
    if data.len() < total_length {
        return None;
    }
    let header_size = usize::try_from(header.header_size).ok()?;
    let entry_size = usize::try_from(header.entry_size).ok()?;
    let entry_count = usize::try_from(header.entry_count).ok()?;

    for index in 0..entry_count {
        let offset = header_size.checked_add(index.checked_mul(entry_size)?)?;
        let gpu_index = read_u32(data, offset.checked_add(ENTRY_GPU_OFFSET)?)?;
        let source_id = read_u32(data, offset.checked_add(ENTRY_SOURCE_ID_OFFSET)?)?;
        if source_id != CPU_TEMPERATURE_SOURCE_ID || gpu_index != GLOBAL_SOURCE_GPU_INDEX {
            continue;
        }
        let value = read_f32(data, offset.checked_add(ENTRY_DATA_OFFSET)?)?;
        if value.is_finite() && (-10.0..150.0).contains(&value) {
            return Some(value);
        }
    }
    None
}

#[cfg(windows)]
pub fn read_cpu_temperature(now_secs: i64) -> Option<f32> {
    use std::slice;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Memory::{
            FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
            UnmapViewOfFile,
        },
    };

    struct Mapping(HANDLE);
    impl Drop for Mapping {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    let name: Vec<u16> = "MAHMSharedMemory"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
    if mapping.is_null() {
        return None;
    }
    let mapping = Mapping(mapping);

    let header_view = unsafe { MapViewOfFile(mapping.0, FILE_MAP_READ, 0, 0, HEADER_SIZE) };
    if header_view.Value.is_null() {
        return None;
    }
    let header =
        unsafe { slice::from_raw_parts(header_view.Value.cast::<u8>(), HEADER_SIZE) }.to_vec();
    unsafe {
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
            Value: header_view.Value,
        });
    }
    let length = mapping_length(&header, now_secs)?;

    let view = unsafe { MapViewOfFile(mapping.0, FILE_MAP_READ, 0, 0, length) };
    if view.Value.is_null() {
        return None;
    }
    let data = unsafe { slice::from_raw_parts(view.Value.cast::<u8>(), length) }.to_vec();
    unsafe {
        let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view.Value });
    }
    if data.get(..HEADER_SIZE) != Some(header.as_slice()) {
        return None;
    }
    parse_cpu_temperature(&data, now_secs)
}

#[cfg(not(windows))]
pub fn read_cpu_temperature(_now_secs: i64) -> Option<f32> {
    None
}

#[cfg(test)]
mod tests {
    use super::{HEADER_SIZE, mapping_length, parse_cpu_temperature};

    const NOW: i64 = 1_700_000_000;
    const ENTRY_SIZE: usize = 1_324;
    const HEADER_SIZE_U32: u32 = HEADER_SIZE as u32;

    fn fixture(timestamp: i32, entries: &[(u32, u32, f32)]) -> Vec<u8> {
        let entry_count = entries.len();
        let mut data = vec![0; HEADER_SIZE + ENTRY_SIZE * entry_count];
        data[0..4].copy_from_slice(b"MHAM");
        data[4..8].copy_from_slice(&0x0002_0000_u32.to_le_bytes());
        data[8..12].copy_from_slice(&HEADER_SIZE_U32.to_le_bytes());
        data[12..16].copy_from_slice(&(entry_count as u32).to_le_bytes());
        data[16..20].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        data[20..24].copy_from_slice(&timestamp.to_le_bytes());
        data[24..28].copy_from_slice(&0_u32.to_le_bytes());
        data[28..32].copy_from_slice(&0_u32.to_le_bytes());
        for (index, (source_id, gpu_index, value)) in entries.iter().enumerate() {
            let offset = HEADER_SIZE + index * ENTRY_SIZE;
            data[offset..offset + 15].copy_from_slice(b"CPU temperature");
            data[offset + 1_300..offset + 1_304].copy_from_slice(&value.to_le_bytes());
            data[offset + 1_316..offset + 1_320].copy_from_slice(&gpu_index.to_le_bytes());
            data[offset + 1_320..offset + 1_324].copy_from_slice(&source_id.to_le_bytes());
        }
        data
    }

    #[test]
    fn selects_only_the_global_cpu_temperature_source() {
        let data = fixture(
            NOW as i32,
            &[
                (0x80, 0, 64.0),
                (0x90, u32::MAX, 13.0),
                (0x80, u32::MAX, 56.5),
            ],
        );
        assert_eq!(parse_cpu_temperature(&data, NOW), Some(56.5));
        assert_eq!(mapping_length(&data[..HEADER_SIZE], NOW), Some(data.len()));
    }

    #[test]
    fn rejects_missing_sentinel_stale_and_future_readings() {
        assert_eq!(
            parse_cpu_temperature(&fixture(NOW as i32, &[(0x80, u32::MAX, f32::MAX)]), NOW),
            None
        );
        assert_eq!(
            parse_cpu_temperature(&fixture((NOW - 31) as i32, &[(0x80, u32::MAX, 55.0)]), NOW),
            None
        );
        assert_eq!(
            parse_cpu_temperature(&fixture((NOW + 6) as i32, &[(0x80, u32::MAX, 55.0)]), NOW),
            None
        );
    }

    #[test]
    fn rejects_bad_versions_layouts_and_truncated_data() {
        let mut data = fixture(NOW as i32, &[(0x80, u32::MAX, 55.0)]);
        data[4..8].copy_from_slice(&0x0001_0000_u32.to_le_bytes());
        assert_eq!(mapping_length(&data[..HEADER_SIZE], NOW), None);

        let data = fixture(NOW as i32, &[(0x80, u32::MAX, 55.0)]);
        assert_eq!(parse_cpu_temperature(&data[..data.len() - 1], NOW), None);

        let mut data = fixture(NOW as i32, &[(0x80, u32::MAX, 55.0)]);
        data[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(mapping_length(&data[..HEADER_SIZE], NOW), None);
    }
}
