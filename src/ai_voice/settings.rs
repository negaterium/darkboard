//! Opt-in voice service preferences stored independently of the app settings.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{CleartextConsent, ConsentError, OriginError, VoiceOrigin};

const MAX_FILE_BYTES: usize = 4 * 1024;
const SCHEMA_VERSION: u32 = 2;
const MAX_VOICE_ID_BYTES: usize = 64;
const WHISPER: &str = "Whisper";
const KOKORO: &str = "Kokoro";

#[derive(Debug)]
pub enum SettingsError {
    Read(io::Error),
    Write(io::Error),
    TooLarge,
    Json(serde_json::Error),
    ExpectedObject,
    UnsupportedSchema(u32),
    Origin(&'static str, OriginError),
    SavedConsentOrigin(&'static str, OriginError),
    ConsentWithoutOrigin(&'static str),
    SavedConsent(&'static str, ConsentError),
    ApprovalRequired(&'static str),
    InvalidVoiceId,
    KokoroOptionsWithoutOrigin,
    ReadAloudWithoutVoice,
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(
                formatter,
                "Could not read voice.json. Check file access and retry. {error}"
            ),
            Self::Write(error) => write!(
                formatter,
                "Could not save voice.json. Check folder access and retry. {error}"
            ),
            Self::TooLarge => write!(
                formatter,
                "voice.json exceeds 4 KiB. Check the file and retry."
            ),
            Self::Json(error) => write!(formatter, "Check the format of voice.json. {error}"),
            Self::ExpectedObject => write!(formatter, "voice.json must contain a JSON object."),
            Self::UnsupportedSchema(version) => write!(
                formatter,
                "Voice settings version {version} is unsupported. Open the file with a compatible Darkboard version."
            ),
            Self::Origin(service, OriginError::InvalidSyntax) => write!(
                formatter,
                "Enter the {service} address as http://IPv4:port."
            ),
            Self::Origin(service, OriginError::DisallowedAddress) => write!(
                formatter,
                "Use a private or loopback IPv4 address for {service}."
            ),
            Self::SavedConsentOrigin(service, _)
            | Self::ConsentWithoutOrigin(service)
            | Self::SavedConsent(service, ConsentError::Missing) => write!(
                formatter,
                "Check the saved {service} approval in voice.json."
            ),
            Self::ApprovalRequired(service) => write!(
                formatter,
                "Approve unencrypted HTTP for this {service} address and save again."
            ),
            Self::SavedConsent(service, ConsentError::OriginMismatch) => write!(
                formatter,
                "The saved {service} approval in voice.json does not match the address."
            ),
            Self::InvalidVoiceId => write!(
                formatter,
                "Use 1–{MAX_VOICE_ID_BYTES} letters, digits, underscores, or hyphens for the Kokoro voice ID."
            ),
            Self::KokoroOptionsWithoutOrigin => write!(
                formatter,
                "Enter a Kokoro address to save voice options, or choose Clear Kokoro."
            ),
            Self::ReadAloudWithoutVoice => {
                write!(formatter, "Enter a Kokoro voice ID to enable read-aloud.")
            }
        }
    }
}

impl std::error::Error for SettingsError {}

/// Configured services carry explicit consent for their own exact origin.
#[derive(Clone, Debug, Default)]
pub struct VoiceSettings {
    asr: Option<CleartextConsent>,
    kokoro: Option<KokoroSettings>,
}

#[derive(Clone, Debug)]
struct KokoroSettings {
    endpoint: CleartextConsent,
    voice_id: Option<String>,
    read_aloud: bool,
}

#[derive(Deserialize)]
struct VoiceSettingsVersion {
    schema_version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceSettingsV1 {
    #[serde(rename = "schema_version")]
    _schema_version: u32,
    asr_origin: Option<String>,
    asr_cleartext_consent_origin: Option<String>,
}

// Reject unrecognized fields until their schema is explicitly supported.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VoiceSettingsFile {
    schema_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    asr_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    asr_cleartext_consent_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kokoro: Option<KokoroSettingsFile>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, untagged)]
enum KokoroSettingsFile {
    // A named struct variant accepts JSON objects only.
    Named {
        origin: String,
        cleartext_consent_origin: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        voice_id: Option<String>,
        read_aloud: bool,
    },
}

impl VoiceSettings {
    pub fn whisper_origin(&self) -> Option<String> {
        self.asr_endpoint().map(|(origin, _)| origin.to_string())
    }

    pub(crate) fn asr_endpoint(&self) -> Option<(VoiceOrigin, CleartextConsent)> {
        self.asr.map(|consent| (consent.0, consent))
    }

    pub fn kokoro_origin(&self) -> Option<String> {
        self.kokoro
            .as_ref()
            .map(|settings| settings.endpoint.0.to_string())
    }

    pub fn kokoro_voice_id(&self) -> &str {
        self.kokoro
            .as_ref()
            .and_then(|settings| settings.voice_id.as_deref())
            .unwrap_or_default()
    }

    pub fn read_aloud(&self) -> bool {
        self.kokoro_endpoint().is_some()
    }

    pub(super) fn kokoro_endpoint(&self) -> Option<(VoiceOrigin, CleartextConsent, &str)> {
        let settings = self
            .kokoro
            .as_ref()
            .filter(|settings| settings.read_aloud)?;
        Some((
            settings.endpoint.0,
            settings.endpoint,
            settings.voice_id.as_deref()?,
        ))
    }

    pub fn with_whisper(
        &self,
        origin: &str,
        approve_cleartext: bool,
    ) -> Result<Self, SettingsError> {
        Ok(Self {
            asr: edited_endpoint(WHISPER, origin, approve_cleartext, self.asr)?,
            ..self.clone()
        })
    }

    pub fn with_kokoro(
        &self,
        origin: &str,
        approve_cleartext: bool,
        voice_id: &str,
        read_aloud: bool,
    ) -> Result<Self, SettingsError> {
        let previous = self.kokoro.as_ref().map(|settings| settings.endpoint);
        let endpoint = edited_endpoint(KOKORO, origin, approve_cleartext, previous)?;
        let voice_id = (!voice_id.is_empty()).then_some(voice_id);
        let kokoro = match endpoint {
            Some(endpoint) => Some(KokoroSettings::new(endpoint, voice_id, read_aloud)?),
            None if voice_id.is_some() || read_aloud => {
                return Err(SettingsError::KokoroOptionsWithoutOrigin);
            }
            None => None,
        };
        Ok(Self {
            asr: self.asr,
            kokoro,
        })
    }

    pub fn load_from(path: &Path) -> Result<Self, SettingsError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(SettingsError::Read(error)),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(SettingsError::Read)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(SettingsError::TooLarge);
        }
        // Serde also accepts positional arrays for structs. Require named JSON fields.
        if !bytes.trim_ascii_start().starts_with(b"{") {
            return Err(SettingsError::ExpectedObject);
        }
        let version: VoiceSettingsVersion =
            serde_json::from_slice(&bytes).map_err(SettingsError::Json)?;
        match version.schema_version {
            1 => {
                let file: VoiceSettingsV1 =
                    serde_json::from_slice(&bytes).map_err(SettingsError::Json)?;
                Ok(Self {
                    asr: stored_endpoint(
                        WHISPER,
                        file.asr_origin.as_deref(),
                        file.asr_cleartext_consent_origin.as_deref(),
                    )?,
                    kokoro: None,
                })
            }
            SCHEMA_VERSION => {
                let file: VoiceSettingsFile =
                    serde_json::from_slice(&bytes).map_err(SettingsError::Json)?;
                Ok(Self {
                    asr: stored_endpoint(
                        WHISPER,
                        file.asr_origin.as_deref(),
                        file.asr_cleartext_consent_origin.as_deref(),
                    )?,
                    kokoro: file
                        .kokoro
                        .map(KokoroSettingsFile::into_settings)
                        .transpose()?,
                })
            }
            version => Err(SettingsError::UnsupportedSchema(version)),
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<(), SettingsError> {
        let asr_origin = self.whisper_origin();
        let file = VoiceSettingsFile {
            schema_version: SCHEMA_VERSION,
            asr_cleartext_consent_origin: asr_origin.clone(),
            asr_origin,
            kokoro: self.kokoro.as_ref().map(|settings| {
                let origin = settings.endpoint.0.to_string();
                KokoroSettingsFile::Named {
                    cleartext_consent_origin: origin.clone(),
                    origin,
                    voice_id: settings.voice_id.clone(),
                    read_aloud: settings.read_aloud,
                }
            }),
        };
        let mut bytes = serde_json::to_vec_pretty(&file).map_err(SettingsError::Json)?;
        bytes.push(b'\n');
        write_sidecar_atomic(path, &bytes)
    }
}

impl KokoroSettingsFile {
    fn into_settings(self) -> Result<KokoroSettings, SettingsError> {
        let Self::Named {
            origin,
            cleartext_consent_origin,
            voice_id,
            read_aloud,
        } = self;
        let endpoint = validate_stored_endpoint(KOKORO, &origin, Some(&cleartext_consent_origin))?;
        KokoroSettings::new(endpoint, voice_id.as_deref(), read_aloud)
    }
}

impl KokoroSettings {
    fn new(
        endpoint: CleartextConsent,
        voice_id: Option<&str>,
        read_aloud: bool,
    ) -> Result<Self, SettingsError> {
        if voice_id.is_some_and(|id| {
            id.is_empty()
                || id.len() > MAX_VOICE_ID_BYTES
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        }) {
            return Err(SettingsError::InvalidVoiceId);
        }
        if read_aloud && voice_id.is_none() {
            return Err(SettingsError::ReadAloudWithoutVoice);
        }
        Ok(Self {
            endpoint,
            voice_id: voice_id.map(str::to_owned),
            read_aloud,
        })
    }
}

fn stored_endpoint(
    service: &'static str,
    origin: Option<&str>,
    consent_origin: Option<&str>,
) -> Result<Option<CleartextConsent>, SettingsError> {
    match (origin, consent_origin) {
        (Some(origin), consent_origin) => {
            validate_stored_endpoint(service, origin, consent_origin).map(Some)
        }
        (None, Some(_)) => Err(SettingsError::ConsentWithoutOrigin(service)),
        (None, None) => Ok(None),
    }
}

fn validate_stored_endpoint(
    service: &'static str,
    origin: &str,
    consent_origin: Option<&str>,
) -> Result<CleartextConsent, SettingsError> {
    let origin =
        VoiceOrigin::parse(origin).map_err(|error| SettingsError::Origin(service, error))?;
    let consent = consent_origin
        .map(VoiceOrigin::parse)
        .transpose()
        .map_err(|error| SettingsError::SavedConsentOrigin(service, error))?
        .map(CleartextConsent::grant)
        .ok_or(SettingsError::SavedConsent(service, ConsentError::Missing))?;
    origin
        .require_cleartext_consent(Some(consent))
        .map_err(|error| SettingsError::SavedConsent(service, error))?;
    Ok(consent)
}

fn edited_endpoint(
    service: &'static str,
    origin: &str,
    approve_cleartext: bool,
    previous: Option<CleartextConsent>,
) -> Result<Option<CleartextConsent>, SettingsError> {
    if origin.is_empty() {
        return Ok(None);
    }
    let origin =
        VoiceOrigin::parse(origin).map_err(|error| SettingsError::Origin(service, error))?;
    let consent = if approve_cleartext {
        CleartextConsent::grant(origin)
    } else {
        previous
            .filter(|consent| consent.0 == origin)
            .ok_or(SettingsError::ApprovalRequired(service))?
    };
    Ok(Some(consent))
}

fn write_sidecar_atomic(path: &Path, bytes: &[u8]) -> Result<(), SettingsError> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(SettingsError::TooLarge);
    }
    let parent = path.parent().ok_or_else(|| {
        SettingsError::Write(io::Error::new(
            io::ErrorKind::InvalidInput,
            "voice settings path has no parent",
        ))
    })?;
    fs::create_dir_all(parent).map_err(SettingsError::Write)?;

    static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary_path = path.with_extension(format!(
        "json.tmp.{}.{stamp}.{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut temporary = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .map_err(SettingsError::Write)?;
    let result = (|| {
        temporary.write_all(bytes)?;
        temporary.sync_all()?;
        drop(temporary);
        // The shared writer can fall back to deleting the destination. A failed
        // replacement must leave the previous voice file available.
        fs::rename(&temporary_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result.map_err(SettingsError::Write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::windows::fs::OpenOptionsExt, path::PathBuf};

    const ASR_ORIGIN: &str = "http://127.0.0.1:9100";
    const TTS_ORIGIN: &str = "http://127.0.0.1:9200";

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT_TEST_ID: AtomicUsize = AtomicUsize::new(0);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "darkboard-voice-settings-{}-{stamp}-{}",
                std::process::id(),
                NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn voice_path(&self) -> PathBuf {
            self.0.join("voice.json")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.voice_path());
            let _ = fs::remove_dir(&self.0);
        }
    }

    fn opted_in() -> VoiceSettings {
        VoiceSettings::default()
            .with_whisper(ASR_ORIGIN, true)
            .unwrap()
    }

    #[test]
    fn absent_file_keeps_dictation_disabled_without_creating_anything() {
        let directory = TestDirectory::new();
        let path = directory.0.join("absent").join("voice.json");
        assert!(
            VoiceSettings::load_from(&path)
                .unwrap()
                .asr_endpoint()
                .is_none()
        );
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn explicit_opt_in_round_trips_and_can_be_cleared() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let settings = opted_in();
        settings.save_to(&path).unwrap();
        assert_eq!(
            VoiceSettings::load_from(&path).unwrap().asr_endpoint(),
            settings.asr_endpoint()
        );
        let file: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["asr_origin"], ASR_ORIGIN);
        assert_eq!(file["asr_cleartext_consent_origin"], ASR_ORIGIN);

        VoiceSettings::default().save_to(&path).unwrap();
        assert!(
            VoiceSettings::load_from(&path)
                .unwrap()
                .asr_endpoint()
                .is_none()
        );
    }

    #[test]
    fn saved_consent_must_be_present_and_match_the_configured_origin() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let mut file = serde_json::json!({"schema_version": 1, "asr_origin": ASR_ORIGIN});
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::SavedConsent(WHISPER, ConsentError::Missing))
        ));

        for different in ["http://127.0.0.2:9100", "http://127.0.0.1:9101"] {
            file["asr_cleartext_consent_origin"] = different.into();
            fs::write(&path, file.to_string()).unwrap();
            assert!(matches!(
                VoiceSettings::load_from(&path),
                Err(SettingsError::SavedConsent(
                    WHISPER,
                    ConsentError::OriginMismatch
                ))
            ));
        }

        file.as_object_mut().unwrap().remove("asr_origin");
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::ConsentWithoutOrigin(WHISPER))
        ));
    }

    #[test]
    fn replacement_requires_fresh_consent_before_any_save() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let settings = opted_in();
        settings.save_to(&path).unwrap();
        let saved = fs::read(&path).unwrap();
        let new_origin = "http://127.0.0.1:9101";
        assert!(matches!(
            settings.with_whisper(new_origin, false),
            Err(SettingsError::ApprovalRequired(WHISPER))
        ));
        assert_eq!(fs::read(&path).unwrap(), saved);

        settings
            .with_whisper(new_origin, true)
            .unwrap()
            .save_to(&path)
            .unwrap();
        assert_eq!(
            VoiceSettings::load_from(&path)
                .unwrap()
                .whisper_origin()
                .as_deref(),
            Some(new_origin)
        );
    }

    #[test]
    fn invalid_origin_and_consent_origin_are_distinguished() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let mut file = serde_json::json!({
            "schema_version": 1,
            "asr_origin": "http://192.0.2.1:9100",
            "asr_cleartext_consent_origin": ASR_ORIGIN,
        });
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::Origin(
                WHISPER,
                OriginError::DisallowedAddress
            ))
        ));

        file["asr_origin"] = ASR_ORIGIN.into();
        file["asr_cleartext_consent_origin"] = "http://127.1:9100".into();
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::SavedConsentOrigin(
                WHISPER,
                OriginError::InvalidSyntax
            ))
        ));
    }

    #[test]
    fn malformed_or_unsupported_schema_never_enables_dictation() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        for input in [
            r#"{"schema_version":1,"asr_origin":"#,
            r#"{"schema_version":1,"schema_version":1}"#,
            r#"{"schema_version":1,"asr_origin":5}"#,
            r#"{"schema_version":1,"unknown":true}"#,
            r#"{"schema_version":1,"kokoro":null}"#,
            r#"{"schema_version":2,"kokoro":{"read_aloud":true}}"#,
            r#"{"schema_version":2,"kokoro":["http://127.0.0.1:9200","http://127.0.0.1:9200","af_heart",true]}"#,
            r#"{"schema_version":2,"kokoro":{"origin":"http://127.0.0.1:9200","cleartext_consent_origin":"http://127.0.0.1:9200","read_aloud":false,"read_aloud":true}}"#,
        ] {
            fs::write(&path, input).unwrap();
            assert!(
                matches!(VoiceSettings::load_from(&path), Err(SettingsError::Json(error)) if error.is_data() || error.is_eof())
            );
        }

        for input in ["null", "[1, null, null]", ""] {
            fs::write(&path, input).unwrap();
            assert!(matches!(
                VoiceSettings::load_from(&path),
                Err(SettingsError::ExpectedObject)
            ));
        }

        fs::write(&path, r#"{"schema_version":3}"#).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::UnsupportedSchema(3))
        ));
    }

    #[test]
    fn v1_load_preserves_whisper_approval_and_v2_migrates_on_save() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let v1 = serde_json::json!({
            "schema_version": 1,
            "asr_origin": ASR_ORIGIN,
            "asr_cleartext_consent_origin": ASR_ORIGIN,
        })
        .to_string();
        fs::write(&path, &v1).unwrap();
        let settings = VoiceSettings::load_from(&path).unwrap();
        assert_eq!(settings.whisper_origin().as_deref(), Some(ASR_ORIGIN));
        assert!(settings.kokoro_origin().is_none());
        assert!(!settings.read_aloud());
        assert_eq!(fs::read_to_string(&path).unwrap(), v1);

        settings
            .with_kokoro(TTS_ORIGIN, true, "af_heart", false)
            .unwrap()
            .save_to(&path)
            .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], 2);
        assert_eq!(saved["asr_cleartext_consent_origin"], ASR_ORIGIN);
        assert_eq!(saved["kokoro"]["cleartext_consent_origin"], TTS_ORIGIN);
        let settings = VoiceSettings::load_from(&path).unwrap();
        assert_eq!(settings.asr_endpoint(), opted_in().asr_endpoint());
        assert_eq!(settings.kokoro_voice_id(), "af_heart");
        assert!(!settings.read_aloud());
    }

    #[test]
    fn service_approvals_edits_and_clears_are_independent() {
        let whisper_only = opted_in();
        assert!(matches!(
            whisper_only.with_kokoro(ASR_ORIGIN, false, "af_heart", true),
            Err(SettingsError::ApprovalRequired(KOKORO))
        ));
        let both = whisper_only
            .with_kokoro(TTS_ORIGIN, true, "af_heart", true)
            .unwrap();
        assert!(matches!(
            both.with_whisper(TTS_ORIGIN, false),
            Err(SettingsError::ApprovalRequired(WHISPER))
        ));
        assert!(matches!(
            both.with_kokoro(ASR_ORIGIN, false, "af_heart", false),
            Err(SettingsError::ApprovalRequired(KOKORO))
        ));
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        both.save_to(&path).unwrap();
        let both = VoiceSettings::load_from(&path).unwrap();
        assert!(both.read_aloud());

        let disabled = both
            .with_kokoro(TTS_ORIGIN, false, "af_heart", false)
            .unwrap();
        assert!(!disabled.read_aloud());
        assert_eq!(disabled.kokoro_origin().as_deref(), Some(TTS_ORIGIN));
        assert_eq!(disabled.whisper_origin().as_deref(), Some(ASR_ORIGIN));

        let kokoro_only = both.with_whisper("", false).unwrap();
        assert!(kokoro_only.whisper_origin().is_none());
        assert_eq!(kokoro_only.kokoro_origin().as_deref(), Some(TTS_ORIGIN));
        assert!(kokoro_only.read_aloud());

        both.with_kokoro("", false, "", false)
            .unwrap()
            .save_to(&path)
            .unwrap();
        let cleared = VoiceSettings::load_from(&path).unwrap();
        assert!(cleared.kokoro_origin().is_none());
        assert!(!cleared.read_aloud());
        assert_eq!(cleared.kokoro_voice_id(), "");
        assert_eq!(cleared.asr_endpoint(), whisper_only.asr_endpoint());
    }

    #[test]
    fn voice_ids_are_bounded_and_required_for_read_aloud() {
        let settings = VoiceSettings::default();
        let longest = "z".repeat(MAX_VOICE_ID_BYTES);
        for id in ["a", "af_heart-2", &longest] {
            assert_eq!(
                settings
                    .with_kokoro(TTS_ORIGIN, true, id, true)
                    .unwrap()
                    .kokoro_voice_id(),
                id
            );
        }
        let too_long = "a".repeat(MAX_VOICE_ID_BYTES + 1);
        for id in [
            " ",
            "af/heart",
            "a\tb",
            "hèart",
            "af_heart+am_adam",
            &too_long,
        ] {
            assert!(matches!(
                settings.with_kokoro(TTS_ORIGIN, true, id, false),
                Err(SettingsError::InvalidVoiceId)
            ));
        }
        assert!(matches!(
            settings.with_kokoro(TTS_ORIGIN, true, "", true),
            Err(SettingsError::ReadAloudWithoutVoice)
        ));
        assert!(matches!(
            settings.with_kokoro("", false, "af_heart", true),
            Err(SettingsError::KokoroOptionsWithoutOrigin)
        ));
    }

    #[test]
    fn stored_kokoro_cannot_borrow_whisper_approval_or_load_an_invalid_voice() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let mut file = serde_json::json!({
            "schema_version": 2,
            "asr_origin": ASR_ORIGIN,
            "asr_cleartext_consent_origin": ASR_ORIGIN,
            "kokoro": {
                "origin": TTS_ORIGIN,
                "cleartext_consent_origin": ASR_ORIGIN,
                "voice_id": "af_heart",
                "read_aloud": true,
            },
        });
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::SavedConsent(
                KOKORO,
                ConsentError::OriginMismatch
            ))
        ));
        file["kokoro"]["cleartext_consent_origin"] = TTS_ORIGIN.into();
        file["kokoro"]["voice_id"] = "af/heart".into();
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::InvalidVoiceId)
        ));
    }

    #[test]
    fn enforces_the_exact_file_cap_in_both_directions() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        opted_in().save_to(&path).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes.resize(MAX_FILE_BYTES, b' ');
        write_sidecar_atomic(&path, &bytes).unwrap();
        assert!(
            VoiceSettings::load_from(&path)
                .unwrap()
                .asr_endpoint()
                .is_some()
        );

        bytes.push(b' ');
        assert!(matches!(
            write_sidecar_atomic(&path, &bytes),
            Err(SettingsError::TooLarge)
        ));
        assert_eq!(fs::read(&path).unwrap(), &bytes[..MAX_FILE_BYTES]);

        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            VoiceSettings::load_from(&path),
            Err(SettingsError::TooLarge)
        ));
    }

    #[test]
    fn failed_replacement_preserves_the_previous_file_and_cleans_up() {
        let directory = TestDirectory::new();
        let path = directory.voice_path();
        let settings = opted_in();
        settings.save_to(&path).unwrap();
        let saved = fs::read(&path).unwrap();
        let guard = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(
            matches!(VoiceSettings::load_from(&path), Err(SettingsError::Read(error)) if error.raw_os_error().is_some())
        );
        assert!(
            matches!(VoiceSettings::default().save_to(&path), Err(SettingsError::Write(error)) if error.raw_os_error().is_some())
        );
        drop(guard);

        assert_eq!(fs::read(&path).unwrap(), saved);
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }
}
