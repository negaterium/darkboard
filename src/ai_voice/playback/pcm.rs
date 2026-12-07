use super::{RenderError, SpeechClip};
use std::mem::MaybeUninit;
use std::time::Duration;

pub(super) const HEADER_BYTES: usize = 18;
pub(super) const EXTENSION_BYTES: usize = 22;
const SUBTYPE_SUFFIX: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];
const SOURCE_RATE: u32 = SpeechClip::SAMPLE_RATE_HZ;

enum Encoding {
    Float,
    Pcm { valid_bits: u16, padding: u16 },
}

pub(super) struct Format {
    rate: u32,
    sample_bytes: usize,
    channels: usize,
    encoding: Encoding,
}

impl Format {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, RenderError> {
        let invalid = RenderError::UnsupportedFormat;
        let Some((header, extension)) = bytes.split_first_chunk::<HEADER_BYTES>() else {
            return Err(invalid);
        };
        let tag = le_u16(&header[..2]);
        let channels = le_u16(&header[2..4]);
        let rate = le_u32(&header[4..8]);
        let frame_bytes = le_u16(&header[12..14]);
        let bits = le_u16(&header[14..16]);
        if !(44_100..=96_000).contains(&rate)
            || !matches!(channels, 1 | 2)
            || !matches!(bits, 16 | 24 | 32)
            || channels * (bits / 8) != frame_bytes
            || rate * u32::from(frame_bytes) != le_u32(&header[8..12])
            || usize::from(le_u16(&header[16..18])) != extension.len()
        {
            return Err(invalid);
        }
        let (tag, valid_bits) = match (tag, extension) {
            (1 | 3, []) => (tag, bits),
            (0xfffe, ext) if ext.len() == EXTENSION_BYTES => {
                let mask = le_u32(&ext[2..6]);
                if !matches!((channels, mask), (_, 0) | (1, 1 | 4) | (2, 3))
                    || ext[8..10] != [0, 0]
                    || ext[10..] != SUBTYPE_SUFFIX
                {
                    return Err(invalid);
                }
                (le_u16(&ext[6..8]), le_u16(&ext[..2]))
            }
            _ => return Err(invalid),
        };
        let encoding = match tag {
            3 if bits == 32 && valid_bits == 32 => Encoding::Float,
            1 if (1..=bits).contains(&valid_bits) => Encoding::Pcm {
                valid_bits,
                padding: bits - valid_bits,
            },
            _ => return Err(invalid),
        };
        Ok(Self {
            rate,
            sample_bytes: usize::from(bits / 8),
            channels: usize::from(channels),
            encoding,
        })
    }

    pub(super) fn buffer_bytes(&self, frames: u32) -> Option<usize> {
        (frames > 0 && frames <= self.rate / 10)
            .then(|| frames as usize * self.sample_bytes * self.channels)
    }

    fn encode(&self, sample: f64, output: &mut [MaybeUninit<u8>]) {
        let bytes = match self.encoding {
            Encoding::Float => (sample as f32).to_le_bytes(),
            Encoding::Pcm {
                valid_bits,
                padding,
            } => {
                let scale = 1_i64 << (valid_bits - 1);
                let value = ((sample * scale as f64).round() as i64).clamp(-scale, scale - 1);
                ((value << padding) as i32).to_le_bytes()
            }
        };
        for channel in output.chunks_exact_mut(self.sample_bytes) {
            for (dest, byte) in channel.iter_mut().zip(bytes) {
                dest.write(byte);
            }
        }
    }
}

pub(super) struct Resampler<'a> {
    input: &'a [u8],
    format: &'a Format,
    frames: u32,
    position: u64,
}

impl<'a> Resampler<'a> {
    pub(super) fn new(clip: &'a SpeechClip, format: &'a Format) -> Self {
        let input = clip.pcm();
        let source_frames = (input.len() / 2) as u64;
        // The clip has at most 60 seconds of PCM. Every allowed mix rate is
        // above the input rate, so linear interpolation only upsamples.
        let frames = (source_frames * u64::from(format.rate)).div_ceil(u64::from(SOURCE_RATE));
        Self {
            input,
            format,
            frames: frames as u32,
            position: 0,
        }
    }

    pub(super) fn duration(&self) -> Duration {
        Duration::from_nanos(
            (u64::from(self.frames) * 1_000_000_000).div_ceil(u64::from(self.format.rate)),
        )
    }

    pub(super) fn next_batch(&self, available: u32) -> u32 {
        let emitted = self.position / u64::from(SOURCE_RATE);
        available.min(self.frames - emitted as u32)
    }

    pub(super) fn write(&mut self, output: &mut [MaybeUninit<u8>]) {
        let rate = u64::from(self.format.rate);
        let frame_bytes = self.format.sample_bytes * self.format.channels;
        for frame in output.chunks_exact_mut(frame_bytes) {
            let index = (self.position / rate) as usize;
            let fraction = (self.position % rate) as f64 / rate as f64;
            let left = self.sample(index);
            let right = self.sample((index + 1).min(self.input.len() / 2 - 1));
            self.format.encode(left + (right - left) * fraction, frame);
            self.position += u64::from(SOURCE_RATE);
        }
    }

    fn sample(&self, index: usize) -> f64 {
        let offset = index * 2;
        f64::from(i16::from_le_bytes([
            self.input[offset],
            self.input[offset + 1],
        ])) / 32768.0
    }
}

fn le_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().expect("two-byte format field"))
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four-byte format field"))
}

#[cfg(test)]
pub(super) fn fixture_format(tag: u16, rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let frame_bytes = channels * (bits / 8);
    let mut format = Vec::new();
    format.extend(tag.to_le_bytes());
    format.extend(channels.to_le_bytes());
    format.extend(rate.to_le_bytes());
    format.extend((rate * u32::from(frame_bytes)).to_le_bytes());
    format.extend(frame_bytes.to_le_bytes());
    format.extend(bits.to_le_bytes());
    format.extend(0_u16.to_le_bytes());
    format
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolation_and_stereo_mapping_keep_phase_across_batches() {
        let clip = super::super::tests::clip(&[-32768, 16384, 0]);
        let format = Format::parse(&fixture_format(3, 48_000, 2, 32)).unwrap();
        let mut resampler = Resampler::new(&clip, &format);
        let mut frames = Vec::new();
        for available in [1, 3, 4] {
            let count = resampler.next_batch(available);
            let mut dest = vec![MaybeUninit::uninit(); format.buffer_bytes(count).unwrap()];
            resampler.write(&mut dest);
            frames.extend(dest.chunks_exact(4).map(|bytes| {
                f32::from_le_bytes(std::array::from_fn(|i| unsafe { bytes[i].assume_init() }))
            }));
        }
        assert_eq!(resampler.next_batch(1), 0);
        assert_eq!(
            frames,
            [-1., -1., -0.25, -0.25, 0.5, 0.5, 0.25, 0.25, 0., 0., 0., 0.]
        );
    }

    #[test]
    fn validates_mix_format_and_packs_left_aligned_pcm() {
        for (tag, rate, channels, bits) in
            [(3, 48_000, 1, 16), (1, 24_000, 1, 16), (1, 96_000, 3, 32)]
        {
            assert!(Format::parse(&fixture_format(tag, rate, channels, bits)).is_err());
        }
        let mut descriptor = fixture_format(0xfffe, 96_000, 1, 24);
        descriptor[16] = EXTENSION_BYTES as u8;
        descriptor.extend(16_u16.to_le_bytes());
        descriptor.extend(4_u32.to_le_bytes());
        descriptor.extend(1_u32.to_le_bytes());
        descriptor.extend(SUBTYPE_SUFFIX);
        let format = Format::parse(&descriptor).unwrap();
        assert!(format.buffer_bytes(9601).is_none());
        let mut bytes = [MaybeUninit::uninit(); 3];
        format.encode(-1.0, &mut bytes);
        assert_eq!(bytes.map(|byte| unsafe { byte.assume_init() }), [0, 0, 128]);
        format.encode(1.0, &mut bytes);
        assert_eq!(
            bytes.map(|byte| unsafe { byte.assume_init() }),
            [0, 255, 127]
        );
        descriptor[20] = 3;
        assert!(Format::parse(&descriptor).is_err());
    }
}
