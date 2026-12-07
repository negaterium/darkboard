use super::*;
use crate::ai_voice::{CleartextConsent, ConsentError, VoiceOrigin};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::mpsc;
use std::thread;
use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_QUERY_CONTENT_ENCODING, WINHTTP_QUERY_CONTENT_TYPE,
};

const WATCHDOG: Duration = Duration::from_secs(8);
const VOICE: &str = "af_heart";
const INPUT: &str = "Read \"this\"\n\\ café 🦀.";
const JSON: &str = r#"{"model":"kokoro","input":"Read \"this\"\n\\ café 🦀.","voice":"af_heart","response_format":"wav","stream":false}"#;
const FORMAT: &[u8] = b"\x01\0\x01\0\xc0\x5d\0\0\x80\xbb\0\0\x02\0\x10\0";
const PCM: &[u8] = &[0x34, 0x92, 0xff, 0x00];

#[repr(C)]
struct PollFd {
    socket: usize,
    events: i16,
    revents: i16,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAPoll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
}

fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (listener, origin)
}

fn accept(listener: &TcpListener) -> TcpStream {
    const POLLRDNORM: i16 = 0x0100;
    let mut set = PollFd {
        socket: listener.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    assert_eq!(
        unsafe { WSAPoll(&mut set, 1, WATCHDOG.as_millis() as i32) },
        1
    );
    assert_ne!(set.revents & POLLRDNORM, 0);
    let (stream, peer) = listener.accept().unwrap();
    assert!(peer.ip().is_loopback());
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WATCHDOG)).unwrap();
    stream.set_write_timeout(Some(WATCHDOG)).unwrap();
    stream
}

fn assert_no_connection(listener: &TcpListener) {
    assert!(matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
}

fn assert_request(stream: &mut TcpStream, expected_json: &str) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        assert!(head.len() < 4096);
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
    assert_eq!(head.lines().next(), Some("post /v1/audio/speech http/1.1"));
    for (name, value) in [
        ("host", stream.local_addr().unwrap().to_string()),
        ("content-type", "application/json".to_owned()),
        ("content-length", expected_json.len().to_string()),
        ("accept", "audio/wav".to_owned()),
        ("accept-encoding", "identity".to_owned()),
        ("connection", "close".to_owned()),
    ] {
        let prefix = format!("{name}: ");
        let mut values = head.lines().filter_map(|line| line.strip_prefix(&prefix));
        assert_eq!(values.next(), Some(value.as_str()), "{head}");
        assert!(values.next().is_none(), "{head}");
    }
    for name in ["authorization:", "proxy-authorization:", "cookie:"] {
        assert!(!head.lines().any(|line| line.starts_with(name)), "{head}");
    }
    let mut body = vec![0; expected_json.len()];
    stream.read_exact(&mut body).unwrap();
    assert_eq!(body, expected_json.as_bytes());
}

fn with_server(
    expected_json: &str,
    reply: impl FnOnce(&mut TcpStream) + Send,
    run: impl FnOnce(&VoiceSettings) -> Result<SpeechClip, TtsError>,
) -> Result<SpeechClip, TtsError> {
    let (listener, origin) = listener();
    let settings = VoiceSettings::default()
        .with_kokoro(&origin, true, VOICE, true)
        .unwrap();
    thread::scope(|scope| {
        let (release, hold) = mpsc::channel();
        let server = scope.spawn(move || {
            let mut stream = accept(&listener);
            assert_request(&mut stream, expected_json);
            reply(&mut stream);
            // Hold the peer open through cancellation and native callback drain.
            hold.recv_timeout(2 * WATCHDOG).unwrap();
            assert_no_connection(&listener);
            match stream.read(&mut [0]) {
                Ok(0) => (),
                Err(error) if error.kind() == ErrorKind::ConnectionReset => (),
                result => panic!("expected client close after one POST: {result:?}"),
            }
        });
        let result = run(&settings);
        let _ = release.send(());
        server.join().unwrap();
        result
    })
}

fn loopback(reply: impl FnOnce(&mut TcpStream) + Send) -> Result<SpeechClip, TtsError> {
    with_server(JSON, reply, |settings| {
        synthesize(settings, INPUT, action_at(Instant::now()).0)
    })
}

fn head(stream: &mut TcpStream, length: usize) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
}

fn wav(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = b"RIFF\0\0\0\0WAVE".to_vec();
    for (name, chunk) in chunks {
        body.extend_from_slice(*name);
        body.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        body.extend_from_slice(chunk);
        if !chunk.len().is_multiple_of(2) {
            body.push(0);
        }
    }
    let size = (body.len() - 8) as u32;
    body[4..8].copy_from_slice(&size.to_le_bytes());
    body
}

fn kokoro_streaming_wav() -> Vec<u8> {
    let mut body = wav(&[(b"fmt ", FORMAT), (b"LIST", &[0; 26]), (b"data", PCM)]);
    body[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    let data_header = body.windows(4).position(|chunk| chunk == b"data").unwrap();
    body[data_header + 4..data_header + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    body
}

fn serve_wav(body: &[u8]) -> Result<SpeechClip, TtsError> {
    loopback(|stream| {
        head(stream, body.len());
        stream.write_all(body).unwrap();
    })
}

#[test]
fn posts_exact_json_and_returns_pcm_from_the_original_buffer() {
    let body = wav(&[(b"fmt ", FORMAT), (b"JUNK", b"odd"), (b"data", PCM)]);
    let clip = serve_wav(&body).unwrap();
    assert_eq!(clip.pcm(), PCM);
    assert_eq!(clip.pcm().as_ptr(), clip.body[56..].as_ptr());
    let original = body.as_ptr();
    let clip = SpeechClip::from_wav(body).unwrap();
    assert_eq!(clip.body.as_ptr(), original);
}

#[test]
fn accepts_bounded_kokoro_streaming_wav_and_rejects_unpaired_sentinels() {
    let streaming = kokoro_streaming_wav();
    assert_eq!(serve_wav(&streaming).unwrap().pcm(), PCM);

    let mut riff_only = streaming.clone();
    let data_header = riff_only
        .windows(4)
        .position(|chunk| chunk == b"data")
        .unwrap();
    riff_only[data_header + 4..data_header + 8].copy_from_slice(&(PCM.len() as u32).to_le_bytes());
    assert_eq!(
        serve_wav(&riff_only).err(),
        Some(TtsError::Wav(WavError::InvalidRiff))
    );

    let mut data_only = streaming;
    let finite_riff_size = (data_only.len() - 8) as u32;
    data_only[4..8].copy_from_slice(&finite_riff_size.to_le_bytes());
    assert_eq!(
        serve_wav(&data_only).err(),
        Some(TtsError::Wav(WavError::InvalidChunk))
    );
}

#[test]
fn preserves_input_at_the_scalar_cap_and_bounds_escaping() {
    let body = wav(&[(b"fmt ", FORMAT), (b"data", PCM)]);
    for (input, escaped) in [("🦀", "🦀"), ("\u{1}", r"\u0001")] {
        let input = input.repeat(MAX_INPUT_SCALARS);
        let expected = JSON.replace(
            r#"Read \"this\"\n\\ café 🦀."#,
            &escaped.repeat(MAX_INPUT_SCALARS),
        );
        let clip = with_server(
            &expected,
            |stream| {
                head(stream, body.len());
                stream.write_all(&body).unwrap();
            },
            |settings| synthesize(settings, &input, action_at(Instant::now()).0),
        )
        .unwrap();
        assert_eq!(clip.pcm(), PCM);
    }
}

#[test]
fn rejects_unapproved_disabled_invalid_or_stopped_actions_before_connecting() {
    let (listener, origin) = listener();
    let defaults = VoiceSettings::default();
    let whisper_only = defaults.with_whisper(&origin, true).unwrap();
    let disabled = defaults.with_kokoro(&origin, true, VOICE, false).unwrap();
    let enabled = disabled.with_kokoro(&origin, false, VOICE, true).unwrap();
    assert!(matches!(
        whisper_only.with_kokoro(&origin, false, VOICE, true),
        Err(crate::ai_voice::settings::SettingsError::ApprovalRequired(
            "Kokoro"
        ))
    ));
    let (replacement, replacement_origin) = self::listener();
    assert!(matches!(
        enabled.with_kokoro(&replacement_origin, false, VOICE, true),
        Err(crate::ai_voice::settings::SettingsError::ApprovalRequired(
            "Kokoro"
        ))
    ));
    let run = |settings: &VoiceSettings, input: &str| {
        synthesize(settings, input, action_at(Instant::now()).0).err()
    };
    for settings in [&defaults, &whisper_only, &disabled] {
        assert_eq!(run(settings, INPUT), Some(TtsError::ReadAloudUnavailable));
    }
    assert_eq!(run(&enabled, " \r\n\u{2003}"), Some(TtsError::EmptyInput));
    assert_eq!(
        run(&enabled, &"é".repeat(MAX_INPUT_SCALARS + 1)),
        Some(TtsError::InputTooLong)
    );
    assert_eq!(
        run(&enabled, &"🦀".repeat(MAX_INPUT_BYTES / 4 + 1)),
        Some(TtsError::InputTooLong)
    );
    let (action, cancel) = action_at(Instant::now());
    cancel.cancel();
    assert_eq!(
        synthesize(&enabled, INPUT, action).err(),
        Some(TtsError::Transport(PostError::Cancelled))
    );
    let (action, _) = Post::new(Instant::now());
    assert_eq!(
        synthesize(&enabled, INPUT, action).err(),
        Some(TtsError::Transport(PostError::Deadline))
    );

    let origin = VoiceOrigin::parse(&origin).unwrap();
    let replacement_origin = VoiceOrigin::parse(&replacement_origin).unwrap();
    for (consent, error) in [
        (None, ConsentError::Missing),
        (
            Some(CleartextConsent::grant(replacement_origin)),
            ConsentError::OriginMismatch,
        ),
    ] {
        let post = PostRequest {
            origin,
            consent,
            path: PostPath::KokoroSpeech,
            content_type: "application/json",
            segments: &[JSON.as_bytes()],
            expected_content_type: WAV_MIME_TYPE,
            response_limit: MAX_TTS_RESPONSE,
        };
        assert_eq!(
            action_at(Instant::now()).0.send(post),
            Err(PostError::Consent(error))
        );
    }
    assert_no_connection(&listener);
    assert_no_connection(&replacement);
}

#[test]
fn rejects_bad_riff_sizes_chunks_and_duplicate_audio_chunks_from_loopback() {
    let canonical = wav(&[(b"fmt ", FORMAT), (b"data", PCM)]);
    let mut oversized_chunk = canonical.clone();
    oversized_chunk[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut missing_padding = wav(&[(b"fmt ", FORMAT), (b"data", PCM), (b"JUNK", b"x")]);
    missing_padding.pop();
    let size = (missing_padding.len() - 8) as u32;
    missing_padding[4..8].copy_from_slice(&size.to_le_bytes());
    let mut trailing = canonical.clone();
    trailing.push(0);
    for (body, error) in [
        (b"NOT A WAVE".to_vec(), WavError::InvalidRiff),
        (
            canonical[..canonical.len() - 1].to_vec(),
            WavError::InvalidRiff,
        ),
        (trailing, WavError::InvalidRiff),
        (oversized_chunk, WavError::InvalidChunk),
        (missing_padding, WavError::InvalidChunk),
        (
            wav(&[(b"fmt ", FORMAT), (b"fmt ", FORMAT), (b"data", PCM)]),
            WavError::DuplicateChunk,
        ),
        (
            wav(&[(b"fmt ", FORMAT), (b"data", PCM), (b"data", PCM)]),
            WavError::DuplicateChunk,
        ),
        (wav(&[(b"fmt ", FORMAT)]), WavError::MissingChunk),
        (
            wav(&[(b"data", PCM), (b"fmt ", FORMAT)]),
            WavError::MissingChunk,
        ),
    ] {
        assert_eq!(serve_wav(&body).err(), Some(TtsError::Wav(error)));
    }
}

#[test]
fn checks_pcm_format_frame_alignment_and_duration() {
    for (field, invalid_byte) in [(0, 3), (2, 2), (4, 0), (8, 0), (12, 4), (14, 8)] {
        let mut format = FORMAT.to_vec();
        format[field] = invalid_byte;
        let body = wav(&[(b"fmt ", &format), (b"data", PCM)]);
        assert_eq!(
            serve_wav(&body).err(),
            Some(TtsError::Wav(WavError::UnsupportedFormat))
        );
    }
    for pcm in [b"".as_slice(), b"x"] {
        let body = wav(&[(b"fmt ", FORMAT), (b"data", pcm)]);
        assert_eq!(
            serve_wav(&body).err(),
            Some(TtsError::Wav(WavError::InvalidPcm))
        );
    }
    let pcm_limit = SpeechClip::SAMPLE_RATE_HZ as usize * MAX_DURATION_SECS * PCM_FRAME_BYTES;
    let pcm = vec![0; pcm_limit + PCM_FRAME_BYTES];
    let allowed = wav(&[(b"fmt ", FORMAT), (b"data", &pcm[..pcm_limit])]);
    assert_eq!(serve_wav(&allowed).unwrap().pcm().len(), pcm_limit);
    let over = wav(&[(b"fmt ", FORMAT), (b"data", &pcm)]);
    assert_eq!(
        serve_wav(&over).err(),
        Some(TtsError::Wav(WavError::TooLong))
    );
}

#[test]
fn rejects_unexpected_http_headers_and_redirects() {
    for (headers, error) in [
        (
            "Content-Type: application/json\r\n",
            WINHTTP_QUERY_CONTENT_TYPE,
        ),
        (
            "Content-Type: audio/wav\r\nContent-Type: audio/wav\r\n",
            WINHTTP_QUERY_CONTENT_TYPE,
        ),
        (
            "Content-Type: audio/wav\r\nContent-Encoding: gzip\r\n",
            WINHTTP_QUERY_CONTENT_ENCODING,
        ),
    ] {
        let result = loopback(|stream| {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        assert_eq!(
            result.err(),
            Some(TtsError::Transport(PostError::InvalidHeader(error)))
        );
    }
    let (redirect, origin) = listener();
    let result = loopback(|stream| {
        write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: {origin}/v1/audio/speech\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    assert_eq!(
        result.err(),
        Some(TtsError::Transport(PostError::Status(307)))
    );
    assert_no_connection(&redirect);
}

#[test]
fn accepts_chunked_wav_at_the_cap_and_rejects_both_kinds_of_oversize() {
    let metadata = vec![0; MAX_TTS_RESPONSE - 56];
    let body = wav(&[(b"fmt ", FORMAT), (b"JUNK", &metadata), (b"data", PCM)]);
    assert_eq!(body.len(), MAX_TTS_RESPONSE);
    for final_chunk in [b"0\r\n\r\n".as_slice(), b"1\r\nx\r\n0\r\n\r\n"] {
        let result = loopback(|stream| {
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
            stream.write_all(b"\r\n").unwrap();
            stream.write_all(final_chunk).unwrap();
        });
        if final_chunk.starts_with(b"0") {
            assert_eq!(result.unwrap().pcm(), PCM);
        } else {
            assert_eq!(
                result.err(),
                Some(TtsError::Transport(PostError::ResponseTooLarge))
            );
        }
    }
    assert_eq!(
        loopback(|stream| head(stream, MAX_TTS_RESPONSE + 1)).err(),
        Some(TtsError::Transport(PostError::ResponseTooLarge))
    );
}

#[test]
fn cancels_native_reads_with_the_peer_stalled_at_headers_or_body() {
    for operation in ["WinHttpReceiveResponse", "WinHttpReadData"] {
        let (ready, replied) = mpsc::channel();
        let result = with_server(
            JSON,
            move |stream| {
                if operation == "WinHttpReadData" {
                    head(stream, 48);
                    stream.write_all(b"RIFF").unwrap();
                }
                ready.send(()).unwrap();
            },
            |settings| {
                thread::scope(|scope| {
                    let (action, cancel) = action_at(Instant::now());
                    let worker = scope.spawn(move || synthesize(settings, INPUT, action));
                    replied.recv_timeout(WATCHDOG).unwrap();
                    cancel.wait_for_test_operation(operation, WATCHDOG);
                    cancel.cancel();
                    worker.join().unwrap()
                })
            },
        );
        assert_eq!(
            result.err(),
            Some(TtsError::Transport(PostError::Cancelled))
        );
    }
}
