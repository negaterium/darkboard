//! Checked HWiNFO shared-memory CPU/GPU temperature boundary.
//!
//! The parser is platform-neutral and never trusts offsets, record counts, strings, or floating
//! point values from the shared mapping. The Windows adapter below only opens the existing
//! `Global\\HWiNFO_SENS_SM2` mapping; it never starts HWiNFO, installs a driver, or fabricates a
//! CPU or GPU temperature when the mapping is missing or stale.

use std::mem::size_of;

pub const HEADER_SIZE: usize = 44;
pub const MAX_MAPPING_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SENSOR_COUNT: u32 = 1_000;
pub const MAX_RECORD_COUNT: u32 = 20_000;
pub const MAX_AGE_SECONDS: i64 = 30;
const SIGNATURE: u32 = u32::from_le_bytes(*b"HWiS");
const EXPECTED_VERSION: u32 = 2;
const MIN_SENSOR_SIZE: u32 = 264;
const MIN_RECORD_SIZE: u32 = 292;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TemperatureReadings {
    pub cpu_package_c: Option<f32>,
    pub gpu_core_c: Option<f32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Header {
    sensor_offset: u32,
    sensor_size: u32,
    sensor_count: u32,
    record_offset: u32,
    record_size: u32,
    record_count: u32,
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(size_of::<u32>())?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_i64(data: &[u8], offset: usize) -> Option<i64> {
    let bytes = data.get(offset..offset.checked_add(size_of::<i64>())?)?;
    Some(i64::from_le_bytes(bytes.try_into().ok()?))
}

fn read_f64(data: &[u8], offset: usize) -> Option<f64> {
    let bytes = data.get(offset..offset.checked_add(size_of::<f64>())?)?;
    Some(f64::from_le_bytes(bytes.try_into().ok()?))
}

fn parse_header(data: &[u8], now_secs: i64) -> Option<Header> {
    if data.len() < HEADER_SIZE
        || read_u32(data, 0)? != SIGNATURE
        || read_u32(data, 4)? != EXPECTED_VERSION
    {
        return None;
    }
    let timestamp = read_i64(data, 12)?;
    if timestamp > now_secs || now_secs.saturating_sub(timestamp) > MAX_AGE_SECONDS {
        return None;
    }
    let header = Header {
        sensor_offset: read_u32(data, 20)?,
        sensor_size: read_u32(data, 24)?,
        sensor_count: read_u32(data, 28)?,
        record_offset: read_u32(data, 32)?,
        record_size: read_u32(data, 36)?,
        record_count: read_u32(data, 40)?,
    };
    if header.sensor_size < MIN_SENSOR_SIZE
        || header.record_size < MIN_RECORD_SIZE
        || !(1..=MAX_SENSOR_COUNT).contains(&header.sensor_count)
        || !(1..=MAX_RECORD_COUNT).contains(&header.record_count)
        || header.sensor_offset < HEADER_SIZE as u32
        || header.record_offset < HEADER_SIZE as u32
    {
        return None;
    }
    let sensor_end = usize::try_from(header.sensor_offset).ok()?.checked_add(
        usize::try_from(header.sensor_size)
            .ok()?
            .checked_mul(usize::try_from(header.sensor_count).ok()?)?,
    )?;
    let record_end = usize::try_from(header.record_offset).ok()?.checked_add(
        usize::try_from(header.record_size)
            .ok()?
            .checked_mul(usize::try_from(header.record_count).ok()?)?,
    )?;
    let length = sensor_end.max(record_end);
    (length <= MAX_MAPPING_BYTES).then_some(header)
}

/// Return the full mapping length after validating its 44-byte header.
pub fn mapping_length(header: &[u8], now_secs: i64) -> Option<usize> {
    let parsed = parse_header(header, now_secs)?;
    let sensor_end = usize::try_from(parsed.sensor_offset).ok()?.checked_add(
        usize::try_from(parsed.sensor_size)
            .ok()?
            .checked_mul(usize::try_from(parsed.sensor_count).ok()?)?,
    )?;
    let record_end = usize::try_from(parsed.record_offset).ok()?.checked_add(
        usize::try_from(parsed.record_size)
            .ok()?
            .checked_mul(usize::try_from(parsed.record_count).ok()?)?,
    )?;
    Some(sensor_end.max(record_end))
}

fn field_text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    const CP1252_SPECIAL: [char; 32] = [
        '€', '\u{FFFD}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{FFFD}', 'Ž',
        '\u{FFFD}', '\u{FFFD}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ',
        '\u{FFFD}', 'ž', 'Ÿ',
    ];
    let mut text = String::with_capacity(end);
    for byte in &bytes[..end] {
        let character = match *byte {
            0x00..=0x7F => char::from(*byte),
            0x80..=0x9F => CP1252_SPECIAL[usize::from(*byte - 0x80)],
            0xA0..=0xFF => char::from_u32(u32::from(*byte)).unwrap_or('\u{FFFD}'),
        };
        text.push(character);
    }
    text.trim().to_ascii_lowercase()
}

fn rank_cpu_label(label: &str) -> Option<u8> {
    match label {
        "cpu package" => Some(0),
        "cpu (tctl/tdie)" => Some(1),
        "cpu die (average)" => Some(2),
        "cpu (tdie)" => Some(3),
        _ => None,
    }
}

fn rank_gpu_label(label: &str) -> Option<u8> {
    if ["hot spot", "hotspot", "memory", "junction"]
        .iter()
        .any(|excluded| label.contains(excluded))
    {
        return None;
    }
    if label.contains("gpu temperature") {
        Some(0)
    } else if label.contains("gpu core") {
        Some(1)
    } else if label.contains("temperature") {
        Some(2)
    } else if label.contains("gpu") {
        // The shared-memory record kind already identifies this as a temperature reading.
        Some(3)
    } else {
        None
    }
}

fn normalized_sensor_name(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// Parse fresh CPU-package and primary-GPU-core temperatures from a complete HWiNFO mapping.
///
/// When an adapter name is supplied, prefer the matching HWiNFO GPU sensor group. If the
/// mapping contains only one GPU group, use it even when its display name differs slightly.
pub fn parse_temperature_readings(
    data: &[u8],
    now_secs: i64,
    preferred_gpu_name: Option<&str>,
) -> Option<TemperatureReadings> {
    let header = parse_header(data, now_secs)?;
    let sensor_offset = usize::try_from(header.sensor_offset).ok()?;
    let sensor_size = usize::try_from(header.sensor_size).ok()?;
    let record_offset = usize::try_from(header.record_offset).ok()?;
    let record_size = usize::try_from(header.record_size).ok()?;
    let sensor_count = usize::try_from(header.sensor_count).ok()?;
    let record_count = usize::try_from(header.record_count).ok()?;

    let mut best_cpu: Option<(u8, f64)> = None;
    let mut gpu_sensors: Vec<Option<(String, u8, f64)>> = vec![None; sensor_count];
    for index in 0..record_count {
        let offset = record_offset.checked_add(index.checked_mul(record_size)?)?;
        let kind = read_u32(data, offset)?;
        let sensor_index = usize::try_from(read_u32(data, offset.checked_add(4)?)?).ok()?;
        if kind != 1 || sensor_index >= sensor_count {
            continue;
        }
        let sensor_record = sensor_offset.checked_add(sensor_index.checked_mul(sensor_size)?)?;
        let sensor_name =
            field_text(data.get(sensor_record.checked_add(8)?..sensor_record.checked_add(136)?)?);
        let label = field_text(data.get(offset.checked_add(12)?..offset.checked_add(140)?)?);
        let value = read_f64(data, offset.checked_add(284)?)?;
        if !value.is_finite() || !(-10.0..150.0).contains(&value) {
            continue;
        }

        if sensor_name.contains("cpu")
            && let Some(rank) = rank_cpu_label(&label)
            && best_cpu.is_none_or(|(best_rank, _)| rank < best_rank)
        {
            best_cpu = Some((rank, value));
        }

        if sensor_name.contains("gpu")
            && let Some(rank) = rank_gpu_label(&label)
        {
            let current = &mut gpu_sensors[sensor_index];
            if current
                .as_ref()
                .is_none_or(|(_, best_rank, _)| rank < *best_rank)
            {
                *current = Some((sensor_name, rank, value));
            }
        }
    }

    let preferred = preferred_gpu_name
        .map(normalized_sensor_name)
        .unwrap_or_default();
    let gpu_indices: Vec<usize> = gpu_sensors
        .iter()
        .enumerate()
        .filter_map(|(index, reading)| reading.as_ref().map(|_| index))
        .collect();
    let selected_gpu = if preferred.is_empty() {
        gpu_indices.first().copied()
    } else {
        gpu_indices
            .iter()
            .copied()
            .find(|index| {
                gpu_sensors[*index]
                    .as_ref()
                    .is_some_and(|(name, _, _)| normalized_sensor_name(name).contains(&preferred))
            })
            .or_else(|| (gpu_indices.len() == 1).then(|| gpu_indices[0]))
    };
    let gpu_core_c = selected_gpu.and_then(|index| {
        gpu_sensors[index]
            .as_ref()
            .map(|(_, _, value)| *value as f32)
    });

    Some(TemperatureReadings {
        cpu_package_c: best_cpu.map(|(_, value)| value as f32),
        gpu_core_c,
    })
}

/// Compatibility helper for callers that only need the CPU package sensor.
pub fn parse_cpu_temperature(data: &[u8], now_secs: i64) -> Option<f32> {
    parse_temperature_readings(data, now_secs, None)?.cpu_package_c
}

#[cfg(all(
    windows,
    any(
        feature = "home-platform",
        feature = "telemetry-platform",
        feature = "window-platform"
    )
))]
pub fn read_temperature_readings(
    now_secs: i64,
    preferred_gpu_name: Option<&str>,
) -> Option<TemperatureReadings> {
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

    let name: Vec<u16> = "Global\\HWiNFO_SENS_SM2"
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
    parse_temperature_readings(&data, now_secs, preferred_gpu_name)
}

#[cfg(not(all(
    windows,
    any(
        feature = "home-platform",
        feature = "telemetry-platform",
        feature = "window-platform"
    )
)))]
pub fn read_temperature_readings(
    _now_secs: i64,
    _preferred_gpu_name: Option<&str>,
) -> Option<TemperatureReadings> {
    None
}

pub fn read_cpu_temperature(now_secs: i64) -> Option<f32> {
    read_temperature_readings(now_secs, None)?.cpu_package_c
}

#[cfg(test)]
mod tests {
    use super::{
        HEADER_SIZE, MAX_MAPPING_BYTES, TemperatureReadings, field_text, mapping_length,
        parse_cpu_temperature, parse_temperature_readings,
    };

    const NOW: i64 = 1_700_000_000;
    const SENSOR_SIZE: usize = 264;
    const RECORD_SIZE: usize = 292;
    const SENSOR_OFFSET: usize = HEADER_SIZE;
    const RECORD_OFFSET: usize = SENSOR_OFFSET + SENSOR_SIZE;

    fn fixture(timestamp: i64, sensor_name: &str, records: &[(&str, f64)]) -> Vec<u8> {
        let mut data = vec![0u8; RECORD_OFFSET + RECORD_SIZE * records.len()];
        data[0..4].copy_from_slice(b"HWiS");
        data[4..8].copy_from_slice(&2u32.to_le_bytes());
        data[12..20].copy_from_slice(&timestamp.to_le_bytes());
        data[20..24].copy_from_slice(&(SENSOR_OFFSET as u32).to_le_bytes());
        data[24..28].copy_from_slice(&(SENSOR_SIZE as u32).to_le_bytes());
        data[28..32].copy_from_slice(&1u32.to_le_bytes());
        data[32..36].copy_from_slice(&(RECORD_OFFSET as u32).to_le_bytes());
        data[36..40].copy_from_slice(&(RECORD_SIZE as u32).to_le_bytes());
        data[40..44].copy_from_slice(&(records.len() as u32).to_le_bytes());
        data[SENSOR_OFFSET + 8..SENSOR_OFFSET + 8 + sensor_name.len()]
            .copy_from_slice(sensor_name.as_bytes());
        for (index, (label, value)) in records.iter().enumerate() {
            let offset = RECORD_OFFSET + index * RECORD_SIZE;
            data[offset..offset + 4].copy_from_slice(&1u32.to_le_bytes());
            data[offset + 4..offset + 8].copy_from_slice(&0u32.to_le_bytes());
            data[offset + 12..offset + 12 + label.len()].copy_from_slice(label.as_bytes());
            data[offset + 284..offset + 292].copy_from_slice(&value.to_le_bytes());
        }
        data
    }

    #[test]
    fn selects_ranked_cpu_package_sensor() {
        let data = fixture(
            NOW,
            "CPU Package",
            &[("CPU (Tctl/Tdie)", 61.0), ("CPU Package", 54.5)],
        );
        assert_eq!(parse_cpu_temperature(&data, NOW), Some(54.5));
        assert_eq!(mapping_length(&data[..HEADER_SIZE], NOW), Some(data.len()));
    }

    #[test]
    fn selects_gpu_core_temperature_and_ignores_hotspot_or_memory() {
        let data = fixture(
            NOW,
            "GPU [#0]: NVIDIA GeForce RTX",
            &[
                ("GPU Hot Spot", 92.0),
                ("GPU Temperature", 61.5),
                ("GPU Memory Junction", 80.0),
            ],
        );
        assert_eq!(
            parse_temperature_readings(&data, NOW, Some("NVIDIA GeForce RTX")),
            Some(TemperatureReadings {
                cpu_package_c: None,
                gpu_core_c: Some(61.5),
            })
        );
    }

    #[test]
    fn stale_or_future_header_is_unavailable() {
        assert_eq!(
            parse_cpu_temperature(
                &fixture(NOW - 31, "CPU Package", &[("CPU Package", 50.0)]),
                NOW
            ),
            None
        );
        assert_eq!(
            parse_cpu_temperature(
                &fixture(NOW + 1, "CPU Package", &[("CPU Package", 50.0)]),
                NOW
            ),
            None
        );
    }

    #[test]
    fn malformed_offsets_counts_and_values_are_rejected() {
        let mut data = fixture(NOW, "CPU Package", &[("CPU Package", 50.0)]);
        data[28..32].copy_from_slice(&(1_001u32).to_le_bytes());
        assert_eq!(mapping_length(&data[..HEADER_SIZE], NOW), None);

        let mut data = fixture(NOW, "CPU Package", &[("CPU Package", 50.0)]);
        data[40..44].copy_from_slice(&1u32.to_le_bytes());
        data.truncate(data.len() - 1);
        assert_eq!(parse_cpu_temperature(&data, NOW), None);

        let data = fixture(NOW, "CPU Package", &[("CPU Package", f64::NAN)]);
        assert_eq!(parse_cpu_temperature(&data, NOW), None);
    }

    #[test]
    fn mapping_has_a_hard_size_cap() {
        let mut header = vec![0u8; HEADER_SIZE];
        header[0..4].copy_from_slice(b"HWiS");
        header[4..8].copy_from_slice(&2u32.to_le_bytes());
        header[12..20].copy_from_slice(&NOW.to_le_bytes());
        header[20..24].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        header[24..28].copy_from_slice(&(u32::MAX).to_le_bytes());
        header[28..32].copy_from_slice(&1u32.to_le_bytes());
        header[32..36].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        header[36..40].copy_from_slice(&(u32::MAX).to_le_bytes());
        header[40..44].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(mapping_length(&header, NOW), None);
        const { assert!(MAX_MAPPING_BYTES < usize::MAX) };
    }

    #[test]
    fn labels_use_windows_1252_lossy_decoding() {
        assert_eq!(field_text(&[b'C', b'P', b'U', 0x80, 0]), "cpu€");
    }
}
