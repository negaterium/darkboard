//! Platform-neutral master-output audio state.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioStatus {
    Unavailable,
    Ready,
    Stale,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSnapshot {
    pub status: AudioStatus,
    pub volume_percent: Option<u8>,
    pub muted: Option<bool>,
    pub detail: String,
}

impl AudioSnapshot {
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            status: AudioStatus::Unavailable,
            volume_percent: None,
            muted: None,
            detail: detail.into(),
        }
    }

    pub fn ready(volume_scalar: f32, muted: bool) -> Self {
        let volume_scalar = if volume_scalar.is_finite() {
            volume_scalar.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            status: AudioStatus::Ready,
            volume_percent: Some((volume_scalar * 100.0).round() as u8),
            muted: Some(muted),
            detail: "Default output".to_string(),
        }
    }

    pub fn status_label(&self) -> String {
        let status = match self.status {
            AudioStatus::Unavailable => "unavailable",
            AudioStatus::Ready => "ready",
            AudioStatus::Stale => "stale",
        };
        if self.detail.trim().is_empty() {
            format!("Audio · {status}")
        } else {
            format!("Audio · {status} · {}", self.detail)
        }
    }

    pub fn volume_label(&self) -> String {
        self.volume_percent.map_or_else(
            || "Volume n/a".to_string(),
            |value| format!("Volume {value}%"),
        )
    }

    pub fn mute_label(&self) -> &'static str {
        match self.muted {
            Some(true) => "Unmute",
            Some(false) => "Mute",
            None => "Mute n/a",
        }
    }

    pub fn is_available(&self) -> bool {
        matches!(self.status, AudioStatus::Ready)
    }
}

impl Default for AudioSnapshot {
    fn default() -> Self {
        Self::unavailable("provider not enabled")
    }
}

#[cfg(test)]
mod tests {
    use super::AudioSnapshot;

    #[test]
    fn audio_labels_keep_missing_state_explicit() {
        let unavailable = AudioSnapshot::unavailable("provider not enabled");
        assert_eq!(unavailable.volume_label(), "Volume n/a");
        assert_eq!(unavailable.mute_label(), "Mute n/a");
        assert!(!unavailable.is_available());
    }

    #[test]
    fn ready_audio_clamps_and_formats_scalar() {
        let snapshot = AudioSnapshot::ready(1.5, true);
        assert_eq!(snapshot.volume_label(), "Volume 100%");
        assert_eq!(snapshot.mute_label(), "Unmute");
        assert!(snapshot.is_available());
    }
}
