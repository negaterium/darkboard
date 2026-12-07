//! Whisper ASR Webservice 1.9.1 wire adapter, verified against loopback only.
//! The file part carries canonical 16 kHz mono PCM16 LE WAV. The provisional
//! response contract is HTTP 200 with UTF-8 `text/plain` and up to 24 KiB.

use super::settings::VoiceSettings;
use super::transport::{MAX_ASR_RESPONSE, Post, PostCancel, PostError, PostPath, PostRequest};
use super::wav::{WavError, frame_asr_wav};
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AsrError {
    MissingWhisperSettings,
    Recording(WavError),
    BoundaryRandom(i32),
    BoundaryCollision,
    Transport(PostError),
    InvalidUtf8,
    EmptyTranscript,
}

impl From<PostError> for AsrError {
    fn from(error: PostError) -> Self {
        Self::Transport(error)
    }
}

pub(super) fn action_at(finished_at: Instant) -> (Post, PostCancel) {
    Post::new(finished_at + Duration::from_secs(30))
}

/// Send a completed recording through a single action with its original deadline.
pub(super) fn transcribe(
    settings: &VoiceSettings,
    pcm: &[u8],
    action: Post,
) -> Result<String, AsrError> {
    action.check_active()?;
    let (origin, consent) = settings
        .asr_endpoint()
        .ok_or(AsrError::MissingWhisperSettings)?;
    let (wav, pcm) = frame_asr_wav(pcm).map_err(AsrError::Recording)?;
    let boundary = multipart_boundary(&wav, pcm, &action)?;
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let prefix = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"audio_file\"; filename=\"recording.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\n"
    );
    let suffix = format!("\r\n--{boundary}--\r\n");

    action.send_and_decode(
        PostRequest {
            origin,
            consent: Some(consent),
            path: PostPath::WhisperEnglish,
            content_type: &content_type,
            segments: &[prefix.as_bytes(), &wav, pcm, suffix.as_bytes()],
            expected_content_type: "text/plain",
            response_limit: MAX_ASR_RESPONSE,
        },
        |body| {
            let transcript = String::from_utf8(body).map_err(|_| AsrError::InvalidUtf8)?;
            if transcript.trim().is_empty() {
                return Err(AsrError::EmptyTranscript);
            }
            Ok(transcript)
        },
    )
}

fn multipart_boundary(wav: &[u8], pcm: &[u8], action: &Post) -> Result<String, AsrError> {
    for _ in 0..4 {
        action.check_active()?;
        let mut random = [0; 16];
        // The system RNG fills this entire stack buffer on success.
        let status = unsafe {
            BCryptGenRandom(
                null_mut(),
                random.as_mut_ptr(),
                random.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(AsrError::BoundaryRandom(status));
        }

        // A delimiter always contains the boundary token. Exclude the token
        // from the file bytes, including matches across the WAV/PCM seam.
        let boundary = format!("darkboard-asr-{:032x}", u128::from_le_bytes(random));
        if !contains_boundary(wav, pcm, boundary.as_bytes()) {
            return Ok(boundary);
        }
    }
    Err(AsrError::BoundaryCollision)
}

fn contains_boundary(wav: &[u8], pcm: &[u8], boundary: &[u8]) -> bool {
    [wav, pcm].into_iter().any(|segment| {
        segment
            .windows(boundary.len())
            .any(|bytes| bytes == boundary)
    }) || (1..boundary.len()).any(|split| {
        let (start, end) = boundary.split_at(split);
        wav.ends_with(start) && pcm.starts_with(end)
    })
}

#[cfg(test)]
mod tests;
