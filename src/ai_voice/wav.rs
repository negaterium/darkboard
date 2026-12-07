const SAMPLE_RATE: u32 = 16_000;
const SAMPLE_BYTES: u16 = 2;
const MAX_PCM_BYTES: usize = 960_000 * SAMPLE_BYTES as usize;
const HEADER_BYTES: usize = 44;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum WavError {
    Empty,
    Misaligned,
    TooLarge,
}

/// Frame already-converted 16 kHz mono PCM16 LE as (WAV header, original PCM).
/// Send the two segments in order; no payload copy or RIFF padding is needed.
pub(super) fn frame_asr_wav(pcm: &[u8]) -> Result<([u8; HEADER_BYTES], &[u8]), WavError> {
    if pcm.is_empty() {
        return Err(WavError::Empty);
    }
    if pcm.len() % usize::from(SAMPLE_BYTES) != 0 {
        return Err(WavError::Misaligned);
    }
    if pcm.len() > MAX_PCM_BYTES {
        return Err(WavError::TooLarge);
    }

    let data_size = u32::try_from(pcm.len()).map_err(|_| WavError::TooLarge)?;
    // RIFF's size excludes the initial tag and size field (8 bytes).
    let riff_size = data_size
        .checked_add((HEADER_BYTES - 8) as u32)
        .ok_or(WavError::TooLarge)?;

    let mut header = [0; HEADER_BYTES];
    header[..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM format tag
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // Mono
    header[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(SAMPLE_RATE * u32::from(SAMPLE_BYTES)).to_le_bytes());
    header[32..34].copy_from_slice(&SAMPLE_BYTES.to_le_bytes()); // Block alignment
    header[34..36].copy_from_slice(&(SAMPLE_BYTES * 8).to_le_bytes()); // Bits per sample
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_size.to_le_bytes());
    Ok((header, pcm))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_one_sample_with_a_canonical_header_and_borrows_pcm() {
        let pcm = [0x34, 0x92];
        let (header, payload) = frame_asr_wav(&pcm).unwrap();
        assert_eq!(
            &header,
            b"RIFF\x26\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\
              \x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x02\x00\x00\x00"
        );
        assert_eq!(payload, pcm);
        assert_eq!(payload.as_ptr(), pcm.as_ptr());
    }

    #[test]
    fn accepts_the_full_sixty_seconds_and_encodes_both_sizes() {
        let pcm = vec![0x42; 1_920_000];
        let (header, payload) = frame_asr_wav(&pcm).unwrap();
        assert_eq!(
            &header,
            b"RIFF\x24\x4c\x1d\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\
              \x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x4c\x1d\x00"
        );
        assert_eq!(payload.len(), 1_920_000);
        assert_eq!(payload.as_ptr(), pcm.as_ptr());
    }

    #[test]
    fn rejects_empty_partial_sample_and_one_sample_over_limit() {
        assert_eq!(frame_asr_wav(&[]), Err(WavError::Empty));
        assert_eq!(frame_asr_wav(&[1, 2, 3]), Err(WavError::Misaligned));
        assert_eq!(frame_asr_wav(&vec![0; 1_920_002]), Err(WavError::TooLarge));
    }
}
