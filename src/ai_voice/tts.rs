//! Provisional Kokoro 0.10.0 wire adapter, verified against loopback only.
//! The actual service's request fields, response type, and WAV format still
//! need to be verified. The current contract accepts audio/wav with 24 kHz
//! mono signed 16-bit little-endian PCM.

use super::settings::VoiceSettings;
use super::transport::{
    MAX_TTS_RESPONSE, MAX_TTS_UPLOAD, Post, PostCancel, PostError, PostPath, PostRequest,
};
use serde::Serialize;
use std::ops::Range;
use std::time::{Duration, Instant};

pub(super) const MAX_INPUT_BYTES: usize = 4 * 1024;
const MAX_INPUT_SCALARS: usize = 1000;
const MAX_DURATION_SECS: usize = 60;
const PCM_FRAME_BYTES: usize = 2;
const WAV_MIME_TYPE: &str = "audio/wav";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TtsError {
    ReadAloudUnavailable,
    EmptyInput,
    InputTooLong,
    EncodeRequest,
    Transport(PostError),
    Wav(WavError),
}

impl From<PostError> for TtsError {
    fn from(error: PostError) -> Self {
        Self::Transport(error)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WavError {
    InvalidRiff,
    InvalidChunk,
    DuplicateChunk,
    MissingChunk,
    UnsupportedFormat,
    InvalidPcm,
    TooLong,
}

/// Validated mono PCM16 samples backed by the original response allocation.
pub(super) struct SpeechClip {
    body: Vec<u8>,
    pcm: Range<usize>,
}

impl SpeechClip {
    pub(super) const SAMPLE_RATE_HZ: u32 = 24_000;

    pub(super) fn pcm(&self) -> &[u8] {
        &self.body[self.pcm.clone()]
    }

    pub(super) fn from_wav(body: Vec<u8>) -> Result<Self, TtsError> {
        let pcm = pcm_range(&body).map_err(TtsError::Wav)?;
        Ok(Self { body, pcm })
    }
}

#[derive(Serialize)]
struct SpeechRequest<'a> {
    model: &'static str,
    input: &'a str,
    voice: &'a str,
    response_format: &'static str,
    stream: bool,
}

pub(super) fn action_at(clicked_at: Instant) -> (Post, PostCancel) {
    Post::new(clicked_at + Duration::from_secs(30))
}

pub(super) fn validate_input(input: &str) -> Result<(), TtsError> {
    if input.len() > MAX_INPUT_BYTES || input.chars().count() > MAX_INPUT_SCALARS {
        return Err(TtsError::InputTooLong);
    }
    if input.trim().is_empty() {
        return Err(TtsError::EmptyInput);
    }
    Ok(())
}

/// Synthesize a single explicit read-aloud snapshot on its action owner.
pub(super) fn synthesize(
    settings: &VoiceSettings,
    input: &str,
    action: Post,
) -> Result<SpeechClip, TtsError> {
    action.check_active()?;
    let (origin, consent, voice) = settings
        .kokoro_endpoint()
        .ok_or(TtsError::ReadAloudUnavailable)?;
    validate_input(input)?;

    let request = SpeechRequest {
        model: "kokoro",
        input,
        voice,
        response_format: "wav",
        stream: false,
    };
    // Writing into a fixed slice also caps escaped JSON without reallocating.
    let mut buffer = [0; MAX_TTS_UPLOAD];
    let mut remaining = buffer.as_mut_slice();
    serde_json::to_writer(&mut remaining, &request).map_err(|_| TtsError::EncodeRequest)?;
    let written = MAX_TTS_UPLOAD - remaining.len();
    action.send_and_decode(
        PostRequest {
            origin,
            consent: Some(consent),
            path: PostPath::KokoroSpeech,
            content_type: "application/json",
            segments: &[&buffer[..written]],
            expected_content_type: WAV_MIME_TYPE,
            response_limit: MAX_TTS_RESPONSE,
        },
        SpeechClip::from_wav,
    )
}

fn pcm_range(body: &[u8]) -> Result<Range<usize>, WavError> {
    let (riff, _) = body
        .split_first_chunk::<12>()
        .ok_or(WavError::InvalidRiff)?;
    let riff_size = read_u32(&riff[4..8]);
    let streaming_riff = riff_size == u32::MAX;
    if &riff[..4] != b"RIFF"
        || &riff[8..] != b"WAVE"
        || (!streaming_riff
            && usize::try_from(riff_size)
                .ok()
                .and_then(|size| size.checked_add(8))
                != Some(body.len()))
    {
        return Err(WavError::InvalidRiff);
    }

    let mut offset = riff.len();
    let mut format_found = false;
    let mut pcm = None;
    let mut streaming_data = false;
    while offset < body.len() {
        let (header, _) = body[offset..]
            .split_first_chunk::<8>()
            .ok_or(WavError::InvalidChunk)?;
        let start = offset + header.len();
        let declared_size = read_u32(&header[4..]);
        let is_streaming_data = &header[..4] == b"data" && declared_size == u32::MAX;
        if declared_size == u32::MAX && (!streaming_riff || !is_streaming_data) {
            return Err(WavError::InvalidChunk);
        }
        let size = if is_streaming_data {
            // The transport already bounded the complete body. A streaming
            // data chunk is valid only when it consumes the rest of that body.
            body.len().checked_sub(start).ok_or(WavError::InvalidChunk)?
        } else {
            usize::try_from(declared_size).map_err(|_| WavError::InvalidChunk)?
        };
        let end = start.checked_add(size).ok_or(WavError::InvalidChunk)?;
        let next = end.checked_add(size % 2).ok_or(WavError::InvalidChunk)?;
        if next > body.len() || (size % 2 != 0 && body[end] != 0) {
            return Err(WavError::InvalidChunk);
        }
        if is_streaming_data && next != body.len() {
            return Err(WavError::InvalidChunk);
        }
        offset = next;

        match &header[..4] {
            b"fmt " => {
                if format_found {
                    return Err(WavError::DuplicateChunk);
                }
                validate_format(&body[start..end])?;
                format_found = true;
            }
            b"data" => {
                if pcm.is_some() {
                    return Err(WavError::DuplicateChunk);
                }
                if !format_found {
                    return Err(WavError::MissingChunk);
                }
                streaming_data = is_streaming_data;
                if size == 0 || !size.is_multiple_of(PCM_FRAME_BYTES) {
                    return Err(WavError::InvalidPcm);
                }
                if size / PCM_FRAME_BYTES > SpeechClip::SAMPLE_RATE_HZ as usize * MAX_DURATION_SECS
                {
                    return Err(WavError::TooLong);
                }
                pcm = Some(start..end);
            }
            _ => {}
        }
    }
    if streaming_riff != streaming_data {
        return Err(WavError::InvalidRiff);
    }
    pcm.ok_or(WavError::MissingChunk)
}

fn validate_format(format: &[u8]) -> Result<(), WavError> {
    let (base, extension) = format
        .split_first_chunk::<16>()
        .ok_or(WavError::UnsupportedFormat)?;
    if !matches!(extension, [] | [0, 0])
        || read_u16(&base[..2]) != 1
        || read_u16(&base[2..4]) != 1
        || read_u32(&base[4..8]) != SpeechClip::SAMPLE_RATE_HZ
        || read_u32(&base[8..12]) != SpeechClip::SAMPLE_RATE_HZ * PCM_FRAME_BYTES as u32
        || read_u16(&base[12..14]) != PCM_FRAME_BYTES as u16
        || read_u16(&base[14..]) != 16
    {
        return Err(WavError::UnsupportedFormat);
    }
    Ok(())
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().expect("two-byte WAV field"))
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four-byte WAV field"))
}

#[cfg(test)]
mod tests;
