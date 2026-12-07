use super::*;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinHttp::WINHTTP_QUERY_CONTENT_TYPE;

const WATCHDOG: Duration = Duration::from_secs(10);
const PCM_LIMIT: usize = 1_920_000;
const RESPONSE_LIMIT: usize = 24 * 1024;

fn listener() -> (TcpListener, VoiceSettings) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let settings = VoiceSettings::default()
        .with_whisper(&format!("http://{}", listener.local_addr().unwrap()), true)
        .unwrap();
    (listener, settings)
}

fn accept(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + WATCHDOG;
    let stream = loop {
        match listener.accept() {
            Ok((stream, peer)) => {
                assert!(peer.ip().is_loopback());
                break stream;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "loopback accept timed out");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("loopback accept failed: {error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(WATCHDOG)).unwrap();
    stream.set_write_timeout(Some(WATCHDOG)).unwrap();
    stream
}

fn assert_no_connection(listener: &TcpListener) {
    assert!(matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock));
}

fn header<'a>(headers: &'a str, name: &str) -> &'a str {
    let mut values = headers.lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then_some(value.trim())
    });
    let value = values.next().unwrap();
    assert!(values.next().is_none(), "duplicate {name}");
    value
}

fn assert_upload(stream: &mut BufReader<TcpStream>, pcm: &[u8]) {
    let mut request_head = Vec::new();
    while !request_head.ends_with(b"\r\n\r\n") {
        assert!(request_head.len() < 4096);
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        request_head.push(byte[0]);
    }
    let request_head = std::str::from_utf8(&request_head).unwrap();
    let (request_line, headers) = request_head.split_once("\r\n").unwrap();
    assert_eq!(
        request_line,
        "POST /asr?language=en&task=transcribe&output=txt&encode=false HTTP/1.1"
    );
    assert_eq!(header(headers, "accept"), "text/plain");
    let boundary = header(headers, "content-type")
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    assert!((1..=70).contains(&boundary.len()));
    assert!(
        boundary
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    );

    let prefix = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"audio_file\"; filename=\"recording.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
    );
    let suffix = format!("\r\n--{boundary}--\r\n");
    let content_length = header(headers, "content-length").parse::<usize>().unwrap();
    assert_eq!(content_length, prefix.len() + 44 + pcm.len() + suffix.len());
    assert!(content_length <= 2 * 1024 * 1024);

    let mut body = vec![0; content_length];
    stream.read_exact(&mut body).unwrap();
    let (actual_prefix, file_and_suffix) = body.split_at(prefix.len());
    let (wav, actual_suffix) = file_and_suffix.split_at(44 + pcm.len());
    assert_eq!(actual_prefix, prefix.as_bytes());
    assert_eq!(actual_suffix, suffix.as_bytes());
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(
        u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize,
        pcm.len() + 36
    );
    assert_eq!(
        &wav[8..40],
        b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data"
    );
    assert_eq!(
        u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
        pcm.len()
    );
    assert_eq!(&wav[44..], pcm);
}

fn loopback(pcm: &[u8], reply: impl FnOnce(&mut TcpStream) + Send) -> Result<String, AsrError> {
    let (listener, settings) = listener();
    thread::scope(|scope| {
        let (release, hold) = mpsc::channel();
        let server = scope.spawn(move || {
            let mut stream = BufReader::new(accept(&listener));
            assert_upload(&mut stream, pcm);
            reply(stream.get_mut());
            // Hold the first connection open through the real native close.
            hold.recv_timeout(2 * WATCHDOG).unwrap();
            assert_no_connection(&listener);
            match stream.read(&mut [0]) {
                Ok(0) => (),
                Err(error) if error.kind() == ErrorKind::ConnectionReset => (),
                result => panic!("unexpected data after the single request: {result:?}"),
            }
        });
        let (action, _) = Post::new(Instant::now() + WATCHDOG);
        let result = transcribe(&settings, pcm, action);
        release.send(()).ok();
        server.join().unwrap();
        result
    })
}

fn response_head(content_type: &str, body_len: usize) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
    )
}

#[test]
fn posts_one_complete_wav_at_the_recording_cap_and_accepts_utf8_at_the_response_cap() {
    let pcm: Vec<u8> = [0x34, 0x92, 0xff, 0x00].repeat(PCM_LIMIT / 4);
    let ending = " naïve 🦀\r\n";
    let expected = "x".repeat(RESPONSE_LIMIT - ending.len()) + ending;
    let actual = loopback(&pcm, |stream| {
        stream
            .write_all(response_head("Text/Plain; charset=\"UTF-8\"", expected.len()).as_bytes())
            .unwrap();
        stream.write_all(expected.as_bytes()).unwrap();
    });
    assert_eq!(actual, Ok(expected));
}

#[test]
fn rejects_invalid_utf8_empty_and_whitespace_responses_from_loopback() {
    for (body, expected) in [
        (b"\xf0\x28\x8c\x28".as_slice(), AsrError::InvalidUtf8),
        (b"".as_slice(), AsrError::EmptyTranscript),
        (" \r\n\u{2003}".as_bytes(), AsrError::EmptyTranscript),
    ] {
        let actual = loopback(&[0x34, 0x92], |stream| {
            stream
                .write_all(response_head("text/plain", body.len()).as_bytes())
                .unwrap();
            stream.write_all(body).unwrap();
        });
        assert_eq!(actual, Err(expected));
    }
}

#[test]
fn rejects_unexpected_media_type_charset_and_over_limit_length_from_loopback() {
    for content_type in ["text/html", "text/plain; charset=iso-8859-1"] {
        let actual = loopback(&[0x34, 0x92], |stream| {
            stream
                .write_all(response_head(content_type, 0).as_bytes())
                .unwrap();
        });
        assert_eq!(
            actual,
            Err(AsrError::Transport(PostError::InvalidHeader(
                WINHTTP_QUERY_CONTENT_TYPE
            )))
        );
    }
    let actual = loopback(&[0x34, 0x92], |stream| {
        stream
            .write_all(response_head("text/plain; charset=utf-8", RESPONSE_LIMIT + 1).as_bytes())
            .unwrap();
    });
    assert_eq!(
        actual,
        Err(AsrError::Transport(PostError::ResponseTooLarge))
    );
}

#[test]
fn rejects_missing_settings_invalid_recordings_and_stopped_actions_before_connecting() {
    let (listener, settings) = listener();
    let (action, _) = Post::new(Instant::now() + WATCHDOG);
    assert_eq!(
        transcribe(&VoiceSettings::default(), &[0, 0], action),
        Err(AsrError::MissingWhisperSettings)
    );
    let oversized = vec![0; PCM_LIMIT + 2];
    for (pcm, error) in [
        (b"".as_slice(), WavError::Empty),
        (b"x".as_slice(), WavError::Misaligned),
        (oversized.as_slice(), WavError::TooLarge),
    ] {
        let (action, _) = Post::new(Instant::now() + WATCHDOG);
        assert_eq!(
            transcribe(&settings, pcm, action),
            Err(AsrError::Recording(error))
        );
    }

    let (action, cancel) = Post::new(Instant::now() + WATCHDOG);
    cancel.cancel();
    assert_eq!(
        transcribe(&settings, &[0, 0], action),
        Err(AsrError::Transport(PostError::Cancelled))
    );
    let (action, _) = Post::new(Instant::now());
    assert_eq!(
        transcribe(&settings, &[0, 0], action),
        Err(AsrError::Transport(PostError::Deadline))
    );
    assert_no_connection(&listener);
}

#[test]
fn detects_boundary_tokens_within_and_across_file_segments() {
    let boundary = b"darkboard-asr-0123456789abcdef0123456789abcdef";
    assert!(contains_boundary(boundary, b"sample", boundary));
    assert!(contains_boundary(b"header", boundary, boundary));
    for split in 1..boundary.len() {
        let (start, end) = boundary.split_at(split);
        assert!(contains_boundary(start, end, boundary), "split {split}");
    }
    assert!(!contains_boundary(
        b"darkboard-asr-",
        b"other bytes",
        boundary
    ));
}
