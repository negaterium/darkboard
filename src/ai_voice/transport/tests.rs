use super::*;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

const WATCHDOG: Duration = Duration::from_secs(8);
const DEADLINE: Duration = Duration::from_secs(3);
const UPLOAD: &[u8] = b"synthetic";
const TYPE: &str = "application/octet-stream";

fn listener() -> TcpListener {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn origin(listener: &TcpListener) -> VoiceOrigin {
    VoiceOrigin::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap()
}

fn request<'a>(
    origin: VoiceOrigin,
    segments: &'a [&'a [u8]],
    response_limit: usize,
) -> PostRequest<'a> {
    PostRequest {
        origin,
        consent: Some(CleartextConsent::grant(origin)),
        path: PostPath::Asr,
        content_type: TYPE,
        segments,
        expected_content_type: TYPE,
        response_limit,
    }
}

// Test-only timed accept, using the same Winsock poll as the separate spike.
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

fn accept(listener: &TcpListener) -> TcpStream {
    const POLLRDNORM: i16 = 0x0100;
    let mut fd = PollFd {
        socket: listener.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    assert_eq!(
        unsafe { WSAPoll(&mut fd, 1, WATCHDOG.as_millis() as i32) },
        1
    );
    assert_ne!(fd.revents & POLLRDNORM, 0);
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

fn assert_request(stream: &mut TcpStream, upload: &[u8]) {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < 4096);
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        headers.push(byte[0]);
    }
    let headers = String::from_utf8(headers).unwrap().to_ascii_lowercase();
    assert!(headers.starts_with("post /asr http/1.1\r\n"), "{headers}");
    for (name, value) in [
        ("content-length", upload.len().to_string()),
        ("host", stream.local_addr().unwrap().to_string()),
        ("content-type", TYPE.to_owned()),
        ("accept", TYPE.to_owned()),
        ("accept-encoding", "identity".to_owned()),
        ("connection", "close".to_owned()),
    ] {
        assert!(
            headers.contains(&format!("\r\n{name}: {value}\r\n")),
            "{headers}"
        );
    }
    for name in ["authorization:", "proxy-authorization:", "cookie:"] {
        assert!(
            !headers.lines().any(|line| line.starts_with(name)),
            "{headers}"
        );
    }
    let mut actual = vec![0; upload.len()];
    stream.read_exact(&mut actual).unwrap();
    assert_eq!(actual, upload);
}

struct Server {
    origin: VoiceOrigin,
    replied: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(upload: Vec<u8>, reply: impl FnOnce(&mut TcpStream) + Send + 'static) -> Self {
        let listener = listener();
        let origin = origin(&listener);
        let (ready, replied) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut stream = accept(&listener);
            assert_request(&mut stream, &upload);
            reply(&mut stream);
            ready.send(()).unwrap();
            // Hold the peer open until after the owner has returned from drain.
            hold.recv_timeout(3 * WATCHDOG)
                .expect("server release watchdog");
            assert_no_connection(&listener);
            match stream.read(&mut [0]) {
                Ok(0) => (),
                Err(error) if error.kind() == ErrorKind::ConnectionReset => (),
                outcome => {
                    panic!("expected a closed request with no further bytes, got {outcome:?}")
                }
            }
        });
        Self {
            origin,
            replied,
            release,
            thread: Some(thread),
        }
    }

    fn finish(mut self) {
        let _ = self.release.send(());
        self.thread.take().unwrap().join().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.release.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn response_head(stream: &mut TcpStream, length: usize) {
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {TYPE}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").unwrap();
}

fn post(server: &Server, limit: usize) -> Result<Vec<u8>, PostError> {
    let (owner, _) = Post::new(Instant::now() + WATCHDOG);
    owner.send(request(server.origin, &[UPLOAD], limit))
}

#[test]
fn sends_segmented_upload_and_returns_response_at_limit() {
    let large = vec![0x42; 2 * WRITE_CHUNK + 17];
    let segments = [b"prefix".as_slice(), &[], large.as_slice(), b"suffix"];
    let expected_body = vec![0x24; MAX_ASR_RESPONSE];
    let wire_body = expected_body.clone();
    let server = Server::start(segments.concat(), move |stream| {
        response_head(stream, wire_body.len());
        stream.write_all(&wire_body).unwrap();
    });
    let (owner, _) = Post::new(Instant::now() + WATCHDOG);
    let result = owner.send(request(server.origin, &segments, expected_body.len()));
    server.finish();
    assert_eq!(result, Ok(expected_body));
}

#[test]
fn rejects_over_limit_chunked_body_and_declared_length() {
    let server = Server::start(UPLOAD.to_vec(), |stream| {
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {TYPE}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nping\r\n1\r\n!\r\n0\r\n\r\n").unwrap();
    });
    let chunked = post(&server, 4);
    server.finish();
    assert_eq!(chunked, Err(PostError::ResponseTooLarge));

    let server = Server::start(UPLOAD.to_vec(), |stream| response_head(stream, 5));
    let declared = post(&server, 4);
    server.finish();
    assert_eq!(declared, Err(PostError::ResponseTooLarge));
}

#[test]
fn rejects_redirect_without_connecting_to_the_target() {
    let target = listener();
    let location = target.local_addr().unwrap();
    let server = Server::start(UPLOAD.to_vec(), move |stream| {
        write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{location}/asr\r\nSet-Cookie: fixture=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let result = post(&server, 16);
    server.finish();
    assert_no_connection(&target);
    assert_eq!(result, Err(PostError::Status(307)));
}

#[test]
fn does_not_retry_status_408_or_send_credentials_on_challenge() {
    for (status, line) in [
        (408, "Request Timeout\r\n"),
        (401, "Unauthorized\r\nWWW-Authenticate: Negotiate\r\n"),
    ] {
        let server = Server::start(UPLOAD.to_vec(), move |stream| {
            write!(
                stream,
                "HTTP/1.1 {status} {line}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let result = post(&server, 16);
        server.finish();
        assert_eq!(result, Err(PostError::Status(status)));
    }
}

#[test]
fn rejects_unexpected_response_headers() {
    for (field, headers) in [
        (
            WINHTTP_QUERY_CONTENT_TYPE,
            "Content-Type: text/html\r\n".to_owned(),
        ),
        (
            WINHTTP_QUERY_CONTENT_TYPE,
            format!("Content-Type: {TYPE}\r\nContent-Type: {TYPE}\r\n"),
        ),
        (
            WINHTTP_QUERY_CONTENT_ENCODING,
            format!("Content-Type: {TYPE}\r\nContent-Encoding: gzip\r\n"),
        ),
    ] {
        let server = Server::start(UPLOAD.to_vec(), move |stream| {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n{headers}Content-Length: 1\r\nConnection: close\r\n\r\nx"
            )
            .unwrap();
        });
        let result = post(&server, 16);
        server.finish();
        assert_eq!(result, Err(PostError::InvalidHeader(field)));
    }
}

#[test]
fn preflight_rejects_unconsented_or_invalid_requests_before_connecting() {
    let listener = listener();
    let origin = origin(&listener);
    let segments = [UPLOAD];
    let other_port = if origin.port.get() == 1 { 2 } else { 1 };
    let other_origin = VoiceOrigin::parse(&format!("http://{}:{other_port}", origin.host)).unwrap();
    let too_large = vec![0; MAX_ASR_UPLOAD + 1];
    let oversized_segments = [too_large.as_slice()];
    for (post, expected) in [
        (
            PostRequest {
                consent: None,
                ..request(origin, &segments, 16)
            },
            PostError::Consent(ConsentError::Missing),
        ),
        (
            PostRequest {
                consent: Some(CleartextConsent::grant(other_origin)),
                ..request(origin, &segments, 16)
            },
            PostError::Consent(ConsentError::OriginMismatch),
        ),
        (
            PostRequest {
                content_type: "x\r\nCookie: adverse",
                ..request(origin, &segments, 16)
            },
            PostError::InvalidRequest,
        ),
        (
            request(origin, &oversized_segments, 16),
            PostError::InvalidRequest,
        ),
        (
            request(origin, &segments, MAX_ASR_RESPONSE + 1),
            PostError::InvalidRequest,
        ),
    ] {
        let (owner, _) = Post::new(Instant::now() + WATCHDOG);
        assert_eq!(owner.send(post), Err(expected));
    }
    let (owner, cancel) = Post::new(Instant::now() + WATCHDOG);
    cancel.cancel();
    assert_eq!(
        owner.send(request(origin, &segments, 16)),
        Err(PostError::Cancelled)
    );
    let (owner, _) = Post::new(Instant::now());
    assert_eq!(
        owner.send(request(origin, &segments, 16)),
        Err(PostError::Deadline)
    );
    assert_no_connection(&listener);
}

fn wait_for_operation(signals: &Signals, name: &'static str) {
    let until = Instant::now() + WATCHDOG;
    let mut state = signals.lock();
    while state.started != Some(name) && !state.closed {
        let remaining = until.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "operation watchdog expired for {name}"
        );
        state = signals.changed.wait_timeout(state, remaining).unwrap().0;
    }
    assert_eq!(state.started, Some(name));
    assert!(!state.closed);
}

fn assert_drained(signals: &Arc<Signals>, api: u32) {
    let state = signals.lock();
    assert!(state.closed);
    assert_eq!(
        state.completion,
        Some(Completion::Error {
            api: api as usize,
            code: ERROR_WINHTTP_OPERATION_CANCELLED,
        })
    );
    drop(state);
    assert!(
        !registrations()
            .values()
            .any(|entry| Arc::ptr_eq(&entry.signals, signals))
    );
}

#[test]
fn cancels_pending_headers_and_drains_without_peer_closing() {
    let server = Server::start(UPLOAD.to_vec(), |_| {});
    let origin = server.origin;
    let (owner, cancel) = Post::new(Instant::now() + WATCHDOG);
    let worker = thread::spawn(move || owner.send(request(origin, &[UPLOAD], 16)));
    server.replied.recv_timeout(WATCHDOG).unwrap();
    wait_for_operation(&cancel.0, "WinHttpReceiveResponse");
    cancel.cancel();
    let result = worker.join().unwrap();
    assert_drained(&cancel.0, API_RECEIVE_RESPONSE);
    server.finish();
    assert_eq!(result, Err(PostError::Cancelled));
}

#[test]
fn deadline_expires_with_partial_body_and_drains_without_peer_closing() {
    let server = Server::start(UPLOAD.to_vec(), |stream| {
        response_head(stream, 8);
        stream.write_all(b"abc").unwrap();
    });
    let origin = server.origin;
    let start = Instant::now();
    let (owner, cancel) = Post::new(start + DEADLINE);
    let worker = thread::spawn(move || owner.send(request(origin, &[UPLOAD], 16)));
    server.replied.recv_timeout(WATCHDOG).unwrap();
    wait_for_operation(&cancel.0, "WinHttpReadData");
    let result = worker.join().unwrap();
    let elapsed = start.elapsed();
    assert_drained(&cancel.0, API_READ_DATA);
    server.finish();
    assert_eq!(result, Err(PostError::Deadline));
    assert!(
        (DEADLINE..WATCHDOG).contains(&elapsed),
        "elapsed: {elapsed:?}"
    );
}

#[test]
fn drains_registered_request_even_when_send_never_started() {
    let listener = listener();
    let (owner, cancel) = Post::new(Instant::now() + WATCHDOG);
    let segments = [UPLOAD];
    let request = Request::open(request(origin(&listener), &segments, 16), &owner).unwrap();
    let context = request.context.unwrap();
    assert!(registrations().contains_key(&context));
    drop(request);
    assert!(cancel.0.lock().closed);
    assert!(!registrations().contains_key(&context));
    assert_no_connection(&listener);
}
