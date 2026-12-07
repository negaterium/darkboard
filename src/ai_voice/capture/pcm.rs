use super::CaptureError;

const OUTPUT_RATE: u32 = 16_000;
const MAX_PCM_BYTES: usize = 1_920_000;
const MAX_BUFFER_BYTES: usize = 76_800;
const TAPS: usize = 128;
const PHASES: usize = 32;
pub(super) const WAVEFORMATEX_BYTES: usize = 18;
pub(super) const EXTENSION_BYTES: usize = 22;
const PCM_TAG: u16 = 1;
const FLOAT_TAG: u16 = 3;
const EXTENSIBLE_TAG: u16 = 0xfffe;
// Bytes 4..16 of KSDATAFORMAT_SUBTYPE_PCM and KSDATAFORMAT_SUBTYPE_IEEE_FLOAT.
const SUBTYPE_SUFFIX: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

#[derive(Clone, Copy)]
enum Encoding {
    Float,
    SignedPcm { padding: u32, scale: f32 },
}

#[derive(Clone, Copy)]
pub(super) struct Format {
    rate: u32,
    frame_bytes: usize,
    sample_bytes: usize,
    encoding: Encoding,
}

impl Format {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, CaptureError> {
        let invalid = CaptureError::UnsupportedFormat;
        let Some(header) = bytes.first_chunk::<WAVEFORMATEX_BYTES>() else {
            return Err(invalid);
        };
        let tag = le_u16(&header[0..2]);
        let channels = le_u16(&header[2..4]);
        let rate = le_u32(&header[4..8]);
        let bytes_per_second = le_u32(&header[8..12]);
        let block_align = le_u16(&header[12..14]);
        let bits = le_u16(&header[14..16]);
        let extension = usize::from(le_u16(&header[16..18]));

        if !(44_100..=96_000).contains(&rate)
            || !matches!(channels, 1 | 2)
            || !matches!(bits, 16 | 24 | 32)
            || (bits / 8).checked_mul(channels) != Some(block_align)
            || rate.checked_mul(u32::from(block_align)) != Some(bytes_per_second)
            || bytes.len() != WAVEFORMATEX_BYTES + extension
        {
            return Err(invalid);
        }

        let (tag, valid_bits) = match (tag, extension) {
            (EXTENSIBLE_TAG, EXTENSION_BYTES) => {
                let mask = le_u32(&bytes[20..24]);
                if !matches!((channels, mask), (_, 0) | (1, 1 | 4) | (2, 3))
                    || bytes[26..28] != [0, 0]
                    || bytes[28..40] != SUBTYPE_SUFFIX
                {
                    return Err(invalid);
                }
                (le_u16(&bytes[24..26]), le_u16(&bytes[18..20]))
            }
            (PCM_TAG | FLOAT_TAG, 0) => (tag, bits),
            _ => return Err(invalid),
        };
        let encoding = match tag {
            FLOAT_TAG if bits == 32 && valid_bits == 32 => Encoding::Float,
            PCM_TAG if (1..=bits).contains(&valid_bits) => Encoding::SignedPcm {
                // Extensible PCM places valid bits in the high bits of the container.
                padding: u32::from(bits - valid_bits),
                scale: 1.0 / (1_u64 << (valid_bits - 1)) as f32,
            },
            _ => return Err(invalid),
        };
        Ok(Self {
            rate,
            frame_bytes: usize::from(block_align),
            sample_bytes: usize::from(bits / 8),
            encoding,
        })
    }

    pub(super) fn packet_bytes(self, frames: u32) -> Option<usize> {
        // The negotiated buffer and each borrowed packet must fit 100 ms.
        if frames > self.rate / 10 {
            return None;
        }
        let bytes = (frames as usize).checked_mul(self.frame_bytes)?;
        (bytes <= MAX_BUFFER_BYTES).then_some(bytes)
    }

    fn mono(self, frame: &[u8]) -> f32 {
        let first = self.sample(&frame[..self.sample_bytes]);
        if self.sample_bytes == self.frame_bytes {
            return first;
        }
        (first + self.sample(&frame[self.sample_bytes..])) * 0.5
    }

    fn sample(self, bytes: &[u8]) -> f32 {
        match self.encoding {
            Encoding::Float => {
                let value = f32::from_bits(le_u32(bytes));
                if value.is_finite() {
                    value.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            }
            Encoding::SignedPcm { padding, scale } => {
                let value = match bytes {
                    &[a, b] => i32::from(i16::from_le_bytes([a, b])),
                    &[a, b, c] => i32::from_le_bytes([0, a, b, c]) >> 8,
                    &[a, b, c, d] => i32::from_le_bytes([a, b, c, d]),
                    _ => unreachable!("sample size validated with mix format"),
                };
                (value >> padding) as f32 * scale
            }
        }
    }
}

fn le_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().expect("16-bit format field"))
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("32-bit format field"))
}

pub(super) struct Pcm {
    format: Format,
    bytes: Vec<u8>,
    phase: u32,
    kernels: [[f32; TAPS]; PHASES],
    history: [f32; TAPS],
    oldest: usize,
    saw_packet: bool,
}

impl Pcm {
    pub(super) fn new(format: Format) -> Result<Self, CaptureError> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(MAX_PCM_BYTES)
            .map_err(|_| CaptureError::Allocation)?;
        Ok(Self {
            format,
            bytes,
            phase: 0,
            kernels: kernels(format.rate),
            history: [0.0; TAPS],
            oldest: 0,
            saw_packet: false,
        })
    }

    /// `None` represents a silent packet. Silence advances both the fractional
    /// clock and the filter history just like the same number of zero frames.
    pub(super) fn push(
        &mut self,
        frames: u32,
        data: Option<&[u8]>,
        discontinuity: bool,
    ) -> Result<(), CaptureError> {
        let len = self.format.packet_bytes(frames);
        if frames == 0 || len.is_none() || data.is_some_and(|data| Some(data.len()) != len) {
            return Err(CaptureError::InvalidPacket);
        }
        if discontinuity && self.saw_packet {
            return Err(CaptureError::Discontinuity);
        }
        self.saw_packet = true;

        let outputs = (self.phase + frames * OUTPUT_RATE) / self.format.rate;
        if self.bytes.len() + outputs as usize * 2 >= MAX_PCM_BYTES {
            return Err(CaptureError::Limit);
        }

        if let Some(data) = data {
            for frame in data.chunks_exact(self.format.frame_bytes) {
                self.push_sample(self.format.mono(frame));
            }
        } else {
            for _ in 0..frames {
                self.push_sample(0.0);
            }
        }
        Ok(())
    }

    fn push_sample(&mut self, mono: f32) {
        self.history[self.oldest] = mono;
        self.oldest = (self.oldest + 1) % TAPS;
        self.phase += OUTPUT_RATE;
        if self.phase < self.format.rate {
            return;
        }
        self.phase -= self.format.rate;
        // This overshoot is < one input frame at the instant an output is due.
        let fraction = self.phase as usize * PHASES / OUTPUT_RATE as usize;
        let kernel = &self.kernels[fraction];
        let (earlier, later) = self.history.split_at(self.oldest);
        let filtered: f32 = later
            .iter()
            .chain(earlier)
            .zip(kernel)
            .map(|(sample, coefficient)| sample * coefficient)
            .sum();
        let sample = (filtered * 32768.0)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
        self.bytes.extend_from_slice(&sample.to_le_bytes());
    }

    pub(super) fn finish(self) -> Result<Vec<u8>, CaptureError> {
        if self.bytes.is_empty() {
            return Err(CaptureError::Empty);
        }
        Ok(self.bytes)
    }
}

fn kernels(rate: u32) -> [[f32; TAPS]; PHASES] {
    // Causal Blackman-windowed sinc, with a 6 kHz cutoff and about 64 frames
    // of delay. Zero history at Start and no synthetic tail at Finish.
    use std::f64::consts::PI;
    let cutoff = 2.0 * 6_000.0 / f64::from(rate);
    let window: [f64; TAPS] = std::array::from_fn(|tap| {
        let angle = 2.0 * PI * tap as f64 / (TAPS - 1) as f64;
        0.42 - 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos()
    });
    std::array::from_fn(|phase| {
        let center = (TAPS - 1) as f64 / 2.0 - phase as f64 / PHASES as f64;
        let coefficients: [f64; TAPS] = std::array::from_fn(|tap| {
            let x = PI * cutoff * (tap as f64 - center);
            let sinc = if x == 0.0 { 1.0 } else { x.sin() / x };
            window[tap] * sinc
        });
        let gain: f64 = coefficients.iter().sum();
        coefficients.map(|value| (value / gain) as f32)
    })
}

#[cfg(test)]
pub(super) fn test_format() -> Format {
    Format::parse(&wave_format(PCM_TAG, 1, 48_000, 16)).unwrap()
}

#[cfg(test)]
fn wave_format(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> {
    let align = channels * (bits / 8);
    let mut format = Vec::new();
    format.extend(tag.to_le_bytes());
    format.extend(channels.to_le_bytes());
    format.extend(rate.to_le_bytes());
    format.extend((rate * u32::from(align)).to_le_bytes());
    format.extend(align.to_le_bytes());
    format.extend(bits.to_le_bytes());
    format.extend(0u16.to_le_bytes());
    format
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extensible(tag: u16, channels: u16, rate: u32, bits: u16, valid: u16, mask: u32) -> Vec<u8> {
        let mut bytes = wave_format(EXTENSIBLE_TAG, channels, rate, bits);
        bytes[16..18].copy_from_slice(&(EXTENSION_BYTES as u16).to_le_bytes());
        bytes.extend(valid.to_le_bytes());
        bytes.extend(mask.to_le_bytes());
        bytes.extend(u32::from(tag).to_le_bytes());
        bytes.extend(SUBTYPE_SUFFIX);
        bytes
    }

    #[test]
    fn decodes_supported_containers_and_left_aligned_valid_bits() {
        for (format, frame, expected) in [
            (wave_format(PCM_TAG, 1, 44_100, 16), vec![0, 0x80], -1.0),
            (wave_format(PCM_TAG, 1, 48_000, 24), vec![0, 0, 0xc0], -0.5),
            (
                wave_format(PCM_TAG, 1, 96_000, 32),
                vec![0, 0, 0, 0x20],
                0.25,
            ),
            (
                extensible(PCM_TAG, 1, 48_000, 24, 20, 4),
                vec![0, 0, 0x40],
                0.5,
            ),
            (
                extensible(PCM_TAG, 1, 48_000, 32, 24, 4),
                vec![0, 0, 0, 0xc0],
                -0.5,
            ),
            (
                wave_format(FLOAT_TAG, 1, 96_000, 32),
                f32::NAN.to_le_bytes().to_vec(),
                0.0,
            ),
            (
                wave_format(FLOAT_TAG, 1, 96_000, 32),
                f32::INFINITY.to_le_bytes().to_vec(),
                0.0,
            ),
            (
                wave_format(FLOAT_TAG, 1, 96_000, 32),
                f32::MAX.to_le_bytes().to_vec(),
                1.0,
            ),
        ] {
            assert_eq!(Format::parse(&format).unwrap().mono(&frame), expected);
        }
        let stereo = Format::parse(&extensible(FLOAT_TAG, 2, 48_000, 32, 32, 3)).unwrap();
        let mut frame = 1.0f32.to_le_bytes().to_vec();
        frame.extend((-0.5f32).to_le_bytes());
        assert_eq!(stereo.mono(&frame), 0.25);
    }

    #[test]
    fn rejects_inconsistent_and_unsupported_formats() {
        for bytes in [
            vec![0; 17],
            wave_format(PCM_TAG, 0, 48_000, 16),
            wave_format(PCM_TAG, 3, 48_000, 16),
            wave_format(PCM_TAG, 1, 44_099, 16),
            wave_format(PCM_TAG, 1, 96_001, 16),
            wave_format(PCM_TAG, 1, 48_000, 8),
            wave_format(FLOAT_TAG, 1, 48_000, 16),
            wave_format(6, 1, 48_000, 16),
            extensible(FLOAT_TAG, 2, 48_000, 32, 24, 3),
            extensible(PCM_TAG, 1, 48_000, 32, 0, 4),
            extensible(PCM_TAG, 1, 48_000, 32, 33, 4),
            extensible(PCM_TAG, 2, 48_000, 16, 16, 4),
            extensible(PCM_TAG, 1, 48_000, 16, 16, 3),
        ] {
            assert_eq!(
                Format::parse(&bytes).err(),
                Some(CaptureError::UnsupportedFormat)
            );
        }
        let bytes = extensible(PCM_TAG, 2, 48_000, 32, 24, 3);
        for length in 0..bytes.len() {
            assert!(Format::parse(&bytes[..length]).is_err());
        }
        for index in [8, 12, 16, 26, 39] {
            let mut malformed = bytes.clone();
            malformed[index] ^= 0x80;
            assert!(Format::parse(&malformed).is_err(), "byte {index}");
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(Format::parse(&extra).is_err());
    }

    #[test]
    fn bounds_packet_bytes_and_rejects_bad_packets_or_later_gaps() {
        let format = Format::parse(&extensible(FLOAT_TAG, 2, 96_000, 32, 32, 3)).unwrap();
        assert_eq!(format.packet_bytes(9_600), Some(76_800));
        assert_eq!(format.packet_bytes(9_601), None);
        assert_eq!(format.packet_bytes(u32::MAX), None);
        let mut pcm = Pcm::new(format).unwrap();
        assert_eq!(pcm.push(0, None, false), Err(CaptureError::InvalidPacket));
        assert_eq!(
            pcm.push(9_601, None, false),
            Err(CaptureError::InvalidPacket)
        );
        assert_eq!(
            pcm.push(6, Some(&[0; 47]), false),
            Err(CaptureError::InvalidPacket)
        );
        assert_eq!(
            pcm.push(6, Some(&[0; 49]), false),
            Err(CaptureError::InvalidPacket)
        );
        assert_eq!(pcm.push(6, None, true), Ok(()));
        assert_eq!(pcm.push(6, None, true), Err(CaptureError::Discontinuity));
    }

    #[test]
    fn output_timing_and_filter_state_are_invariant_to_packet_splits() {
        for rate in [44_100, 48_000, 96_000] {
            let format = Format::parse(&wave_format(FLOAT_TAG, 1, rate, 32)).unwrap();
            let frames = 4_399;
            let signal: Vec<u8> = (0..frames)
                .flat_map(|frame| (frame as f32 * 0.131).sin().to_le_bytes())
                .collect();
            let mut whole = Pcm::new(format).unwrap();
            whole.push(frames, Some(&signal), false).unwrap();
            let mut split = Pcm::new(format).unwrap();
            for packet in signal.chunks(37 * format.frame_bytes) {
                let frames = (packet.len() / format.frame_bytes) as u32;
                split.push(frames, Some(packet), false).unwrap();
            }
            let output = whole.finish().unwrap();
            assert_eq!(output.len(), (frames * OUTPUT_RATE / rate) as usize * 2);
            assert_eq!(output, split.finish().unwrap(), "{rate} Hz");
        }
    }

    #[test]
    fn silent_packets_keep_timing_and_decay_the_existing_filter_history() {
        let mut silent = Pcm::new(test_format()).unwrap();
        let mut zeros = Pcm::new(test_format()).unwrap();
        let loud = [0x7f; 514];
        for pcm in [&mut silent, &mut zeros] {
            pcm.push(257, Some(&loud), false).unwrap();
        }
        silent.push(263, None, false).unwrap();
        zeros.push(263, Some(&[0; 526]), false).unwrap();
        let output = silent.finish().unwrap();
        assert_eq!(output, zeros.finish().unwrap());
        assert_eq!(output.len(), 346);
        assert!(output[..200].iter().any(|&byte| byte != 0));
        assert_eq!(&output[output.len() - 10..], &[0; 10]);
    }

    #[test]
    fn low_pass_preserves_speech_band_and_rejects_high_frequency_aliases() {
        fn rms_at(hz: f32) -> f64 {
            let rate = 96_000;
            let frames = rate / 10;
            let format = Format::parse(&wave_format(FLOAT_TAG, 1, rate, 32)).unwrap();
            let mut pcm = Pcm::new(format).unwrap();
            let signal: Vec<u8> = (0..frames)
                .flat_map(|frame| {
                    let angle = std::f32::consts::TAU * hz * frame as f32 / rate as f32;
                    (0.5 * angle.sin()).to_le_bytes()
                })
                .collect();
            pcm.push(frames, Some(&signal), false).unwrap();
            let output = pcm.finish().unwrap();
            let energy: f64 = output[128..]
                .chunks_exact(2)
                .map(|sample| {
                    (f64::from(i16::from_le_bytes(sample.try_into().unwrap())) / 32_768.0).powi(2)
                })
                .sum();
            (energy / ((output.len() - 128) / 2) as f64).sqrt()
        }
        assert!((0.34..0.37).contains(&rms_at(1_000.0)));
        assert!(rms_at(14_000.0) < 0.001);
    }

    #[test]
    fn returns_no_empty_clip_and_grows_to_the_limit_without_reallocation() {
        assert_eq!(
            Pcm::new(test_format()).unwrap().finish(),
            Err(CaptureError::Empty)
        );
        let mut pcm = Pcm::new(test_format()).unwrap();
        let allocation = pcm.bytes.as_ptr();
        assert_eq!(pcm.bytes.capacity(), MAX_PCM_BYTES);
        pcm.bytes.resize(MAX_PCM_BYTES - 4, 0);
        pcm.push(3, None, false).unwrap();
        assert_eq!(pcm.bytes.len(), MAX_PCM_BYTES - 2);
        assert_eq!(pcm.bytes.as_ptr(), allocation);
        assert_eq!(pcm.push(3, None, false), Err(CaptureError::Limit));
        assert_eq!(pcm.bytes.len(), MAX_PCM_BYTES - 2);
        assert_eq!(pcm.bytes.as_ptr(), allocation);
    }
}
