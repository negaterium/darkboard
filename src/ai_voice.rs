//! LAN voice settings, microphone capture, and read-aloud playback.

mod asr;
mod capture;
pub mod dictation;
pub mod playback;
pub mod settings;
mod transport;
mod tts;
mod wav;

use std::fmt;
use std::net::Ipv4Addr;
use std::num::NonZeroU16;

// The longest permitted form has a 15-byte IPv4 literal and a five-digit port.
const MAX_ORIGIN_BYTES: usize = "http://255.255.255.255:65535".len();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VoiceOrigin {
    host: Ipv4Addr,
    port: NonZeroU16,
}

#[derive(Debug, Eq, PartialEq)]
pub enum OriginError {
    InvalidSyntax,
    DisallowedAddress,
}

/// Separate opt-in to unencrypted HTTP, bound to the exact host and port.
/// Grant only after explicit user consent, never as a side effect of parsing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CleartextConsent(VoiceOrigin);

#[derive(Debug, Eq, PartialEq)]
pub enum ConsentError {
    Missing,
    OriginMismatch,
}

impl VoiceOrigin {
    pub(crate) fn parse(raw: &str) -> Result<Self, OriginError> {
        if raw.len() > MAX_ORIGIN_BYTES {
            return Err(OriginError::InvalidSyntax);
        }
        let (host, port) = raw
            .strip_prefix("http://")
            .and_then(|authority| authority.split_once(':'))
            .ok_or(OriginError::InvalidSyntax)?;

        // The standard IPv4 parser accepts only four decimal octets without
        // leading zeros. Do not feed this input through a URL parser first.
        let host: Ipv4Addr = host.parse().map_err(|_| OriginError::InvalidSyntax)?;
        if !matches!(port.as_bytes(), [b'1'..=b'9', ..])
            || !port.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(OriginError::InvalidSyntax);
        }
        let port = port.parse().map_err(|_| OriginError::InvalidSyntax)?;

        if !matches!(
            host.octets(),
            [10 | 127, ..] | [172, 16..=31, ..] | [192, 168, ..]
        ) {
            return Err(OriginError::DisallowedAddress);
        }
        Ok(Self { host, port })
    }

    pub(crate) fn require_cleartext_consent(
        self,
        consent: Option<CleartextConsent>,
    ) -> Result<(), ConsentError> {
        match consent {
            Some(CleartextConsent(origin)) if origin == self => Ok(()),
            Some(_) => Err(ConsentError::OriginMismatch),
            None => Err(ConsentError::Missing),
        }
    }
}

impl fmt::Display for VoiceOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "http://{}:{}", self.host, self.port)
    }
}

impl CleartextConsent {
    pub(crate) fn grant(origin: VoiceOrigin) -> Self {
        Self(origin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_loopback_and_rfc1918_origins_including_port_extremes() {
        for (input, host, port) in [
            ("http://127.0.0.0:1", [127, 0, 0, 0], 1),
            ("http://127.255.255.255:65535", [127, 255, 255, 255], 65535),
            ("http://10.0.0.0:80", [10, 0, 0, 0], 80),
            ("http://10.255.255.255:9100", [10, 255, 255, 255], 9100),
            ("http://172.16.0.0:80", [172, 16, 0, 0], 80),
            ("http://172.31.255.255:65535", [172, 31, 255, 255], 65535),
            ("http://192.168.0.0:80", [192, 168, 0, 0], 80),
            ("http://192.168.255.255:65535", [192, 168, 255, 255], 65535),
        ] {
            let parsed = VoiceOrigin::parse(input).unwrap();
            assert_eq!(parsed.host.octets(), host, "{input}");
            assert_eq!(parsed.port.get(), port, "{input}");
        }
    }

    #[test]
    fn rejects_all_other_address_classes() {
        for host in [
            "0.0.0.0",
            "8.8.8.8",
            "9.255.255.255",
            "11.0.0.0",
            "100.64.0.1",
            "126.255.255.255",
            "128.0.0.0",
            "169.254.1.1",
            "172.15.255.255",
            "172.32.0.0",
            "192.167.255.255",
            "192.169.0.0",
            "192.0.2.1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            let input = format!("http://{host}:80");
            assert_eq!(
                VoiceOrigin::parse(&input),
                Err(OriginError::DisallowedAddress),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_malformed_and_noncanonical_origins_without_normalizing() {
        for input in [
            "",
            "http://",
            "https://127.0.0.1:80",
            "HTTP://127.0.0.1:80",
            "127.0.0.1:80",
            "http://:80",
            "http://localhost:80",
            "http://host.lan:80",
            "http://[::1]:80",
            "http://[::ffff:127.0.0.1]:80",
            "http://127.1:80",
            "http://2130706433:80",
            "http://0177.0.0.1:80",
            "http://127.0.0.01:80",
            "http://0x7f.0.0.1:80",
            "http://0x7f000001:80",
            "http://127.0.0.256:80",
            "http://127.0.0.1.:80",
            "http://127.0.0.1.1:80",
            "http://%31%32%37.0.0.1:80",
            "http://127。0。0。1:80",
            "http://127.0.0.1",
            "http://127.0.0.1:",
            "http://127.0.0.1:0",
            "http://127.0.0.1:080",
            "http://127.0.0.1:65536",
            "http://127.0.0.1:+80",
            "http://127.0.0.1:-80",
            "http://127.0.0.1:８０",
            "http://127.0.0.1:80:81",
            "http://127.0.0.1:80@8.8.8.8:80",
            "http://user@127.0.0.1:80",
            "http://127.0.0.1:80/",
            "http://127.0.0.1:80/asr",
            "http://127.0.0.1:80\\",
            "http://127.0.0.1:80?",
            "http://127.0.0.1:80#",
            " http://127.0.0.1:80",
            "http://127.0.0.1:80 ",
            "http://127.0.0.1:8\t0",
            "http://127.0.0.1:80\r\n",
            "http://127.0.0.1:80\0",
        ] {
            assert_eq!(
                VoiceOrigin::parse(input),
                Err(OriginError::InvalidSyntax),
                "{input:?}"
            );
        }
        let oversized = format!("http://127.0.0.1:{}", "1".repeat(4096));
        assert_eq!(
            VoiceOrigin::parse(&oversized),
            Err(OriginError::InvalidSyntax)
        );
    }

    #[test]
    fn requires_explicit_consent_to_the_exact_origin() {
        let configured = VoiceOrigin::parse("http://127.0.0.1:9100").unwrap();
        assert_eq!(
            configured.require_cleartext_consent(None),
            Err(ConsentError::Missing)
        );

        let consent = CleartextConsent::grant(configured);
        let same_origin = VoiceOrigin::parse("http://127.0.0.1:9100").unwrap();
        assert_eq!(same_origin.require_cleartext_consent(Some(consent)), Ok(()));

        for replacement in ["http://127.0.0.2:9100", "http://127.0.0.1:9101"] {
            let replacement = VoiceOrigin::parse(replacement).unwrap();
            assert_eq!(
                replacement.require_cleartext_consent(Some(consent)),
                Err(ConsentError::OriginMismatch)
            );
        }
    }
}
