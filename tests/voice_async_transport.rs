#![cfg(all(windows, feature = "ai-voice"))]

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{ErrorKind, Read, Write};
use std::mem::{ManuallyDrop, size_of};
use std::net::{Ipv4Addr, TcpListener};
use std::os::windows::io::AsRawSocket;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::*;

const WATCHDOG: Duration = Duration::from_secs(8);
const DRAIN: Duration = Duration::from_secs(5);
const FIXTURE_HOLD: Duration = Duration::from_secs(20);
const DEADLINE: Duration = Duration::from_secs(3);
const NATIVE_TIMEOUT_MS: i32 = 30_000;
const UPLOAD: &[u8] = b"synthetic";
const PREFIX: &[u8] = b"abc";
const BODY_LEN: usize = PREFIX.len() + 5;

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Sent,
    Headers,
    Read { len: u32 },
    Error { api: usize, code: u32 },
    Invalid,
}

#[derive(Default)]
struct State {
    completion: Option<Event>,
    cancel: bool,
    closed: bool,
}

#[derive(Default)]
struct Signals {
    state: Mutex<State>,
    changed: Condvar,
}

impl Signals {
    fn cancel(&self) {
        self.state.lock().unwrap().cancel = true;
        self.changed.notify_all();
    }

    fn wait<T>(&self, until: Instant, mut check: impl FnMut(&mut State) -> Option<T>) -> Option<T> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(result) = check(&mut state) {
                return Some(result);
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        }
    }
}

struct Registration {
    request: usize,
    signals: Arc<Signals>,
}

// Context values are never-reused integers, not pointers. The registry mutex
// is also the callback-use barrier: a callback holds it for *all* accesses to
// the registration (including the terminal notification). After HANDLE_CLOSING,
// the owner takes that mutex to retire the entry, joining any callback still
// using it. A callback already dispatched but not yet inside the mutex can
// only find a retired key; even its status-info pointer is not dereferenced.
static CALLBACKS: LazyLock<Mutex<HashMap<usize, Registration>>> = LazyLock::new(Mutex::default);
static NEXT_CONTEXT: AtomicUsize = AtomicUsize::new(1);

unsafe extern "system" fn callback(
    handle: *mut c_void,
    context: usize,
    status: u32,
    info: *mut c_void,
    size: u32,
) {
    let callbacks = CALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = callbacks.get(&context) else {
        return;
    };
    let mut state = entry
        .signals
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if entry.request != handle as usize || state.closed {
        state.completion = Some(Event::Invalid);
    } else if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        state.closed = true;
    } else {
        let event = match status {
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Event::Sent,
            WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Event::Headers,
            WINHTTP_CALLBACK_STATUS_READ_COMPLETE => Event::Read { len: size },
            WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
                if !info.is_null() && size as usize == size_of::<WINHTTP_ASYNC_RESULT>() =>
            {
                // WinHTTP owns this status data; copy it only inside this callback.
                let error = unsafe { info.cast::<WINHTTP_ASYNC_RESULT>().read_unaligned() };
                Event::Error {
                    api: error.dwResult,
                    code: error.dwError,
                }
            }
            _ => Event::Invalid,
        };
        state.completion = Some(if state.completion.is_none() {
            event
        } else {
            Event::Invalid
        });
    }
    entry.signals.changed.notify_all();
}

struct Handle(*mut c_void);

impl Handle {
    fn checked(raw: *mut c_void, operation: &str) -> Result<Self> {
        if raw.is_null() {
            Err(last_error(operation))
        } else {
            Ok(Self(raw))
        }
    }

    fn close(&mut self) -> Result<()> {
        let raw = std::mem::replace(&mut self.0, null_mut());
        if raw.is_null() {
            return Ok(());
        }
        check(unsafe { WinHttpCloseHandle(raw) }, "WinHttpCloseHandle")
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn last_error(operation: &str) -> String {
    let code = unsafe { GetLastError() };
    format!("{operation} failed (GetLastError={code})")
}

fn check(ok: i32, operation: &str) -> Result<()> {
    if ok == 0 {
        Err(last_error(operation))
    } else {
        Ok(())
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn option<T>(handle: &Handle, name: u32, value: &T) -> Result<()> {
    check(
        unsafe {
            WinHttpSetOption(
                handle.0,
                name,
                std::ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        },
        &format!("WinHttpSetOption({name})"),
    )
}

struct Core {
    // Declaration order also covers failures before callback registration.
    request: Handle,
    connection: Handle,
    session: Handle,
    context: usize,
    signals: Arc<Signals>,
    // These allocations never move or resize while borrowed by WinHTTP.
    upload: Vec<u8>,
    read: Vec<u8>,
}

struct Request(Option<Core>);

impl Request {
    fn open(port: u16, signals: Arc<Signals>) -> Result<Self> {
        let session = Handle::checked(
            unsafe {
                WinHttpOpen(
                    wide("Darkboard voice loopback test").as_ptr(),
                    WINHTTP_ACCESS_TYPE_NO_PROXY,
                    null(),
                    null(),
                    WINHTTP_FLAG_ASYNC,
                )
            },
            "WinHttpOpen",
        )?;
        check(
            unsafe {
                WinHttpSetTimeouts(
                    session.0,
                    NATIVE_TIMEOUT_MS,
                    NATIVE_TIMEOUT_MS,
                    NATIVE_TIMEOUT_MS,
                    NATIVE_TIMEOUT_MS,
                )
            },
            "WinHttpSetTimeouts",
        )?;
        let connection = Handle::checked(
            unsafe { WinHttpConnect(session.0, wide("127.0.0.1").as_ptr(), port, 0) },
            "WinHttpConnect",
        )?;
        let request = Handle::checked(
            unsafe {
                WinHttpOpenRequest(
                    connection.0,
                    wide("POST").as_ptr(),
                    wide("/voice-test").as_ptr(),
                    null(),
                    null(),
                    null(),
                    0,
                )
            },
            "WinHttpOpenRequest",
        )?;
        option(
            &request,
            WINHTTP_OPTION_DISABLE_FEATURE,
            &(WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION),
        )?;
        option(
            &request,
            WINHTTP_OPTION_AUTOLOGON_POLICY,
            &WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        )?;
        let context = NEXT_CONTEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| "callback context space exhausted")?;
        option(&request, WINHTTP_OPTION_CONTEXT_VALUE, &context)?;
        let core = Core {
            request,
            connection,
            session,
            context,
            signals,
            upload: UPLOAD.to_vec(),
            read: vec![0; BODY_LEN],
        };
        CALLBACKS.lock().unwrap().insert(
            context,
            Registration {
                request: core.request.0 as usize,
                signals: core.signals.clone(),
            },
        );
        let previous = unsafe {
            WinHttpSetStatusCallback(
                core.request.0,
                Some(callback),
                WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
                    | WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
                    | WINHTTP_CALLBACK_FLAG_READ_COMPLETE
                    | WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
                    | WINHTTP_CALLBACK_STATUS_HANDLE_CREATED
                    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
                0,
            )
        };
        // SDK's WINHTTP_INVALID_STATUS_CALLBACK is (WINHTTP_STATUS_CALLBACK)-1;
        // windows-sys represents the return as Option<fn>, without the constant.
        if previous.is_some_and(|f| f as usize == usize::MAX) {
            let error = last_error("WinHttpSetStatusCallback");
            CALLBACKS.lock().unwrap().remove(&context);
            return Err(error);
        }
        Ok(Self(Some(core)))
    }

    fn drain(&mut self) -> Result<Option<Event>> {
        // Quarantine on failure (including a panic): do not free the buffers,
        // retire the callback state, or release parents without the terminal
        // notification. This bounded leak is only a failing-test fallback.
        let mut core = ManuallyDrop::new(self.0.take().expect("request closed twice"));
        let until = Instant::now() + DRAIN;
        core.request.close()?;
        core.signals
            .wait(until, |state| state.closed.then_some(()))
            .ok_or("HANDLE_CLOSING watchdog expired; request state quarantined")?;
        CALLBACKS.lock().unwrap().remove(&core.context);
        let mut core = ManuallyDrop::into_inner(core);
        let last = core.signals.state.lock().unwrap().completion.take();
        core.connection.close()?;
        core.session.close()?;
        Ok(last)
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if self.0.is_some()
            && let Err(error) = self.drain()
        {
            eprintln!("request cleanup while unwinding: {error}");
        }
    }
}

impl Core {
    fn send(&self) -> Result<()> {
        // The BOOL contracts of SendRequest, ReceiveResponse and ReadData:
        // FALSE is failure (GetLastError); TRUE still requires the corresponding
        // completion in async mode, whether delivered inline or later.
        let n = self.upload.len() as u32;
        check(
            unsafe {
                WinHttpSendRequest(
                    self.request.0,
                    null(),
                    0,
                    self.upload.as_ptr().cast(),
                    n,
                    n,
                    self.context,
                )
            },
            "WinHttpSendRequest",
        )
    }

    fn receive(&self) -> Result<()> {
        check(
            unsafe { WinHttpReceiveResponse(self.request.0, null_mut()) },
            "WinHttpReceiveResponse",
        )
    }

    fn read(&mut self) -> Result<()> {
        check(
            // Async ReadData must not receive an lpNumberOfBytesRead pointer.
            unsafe {
                WinHttpReadData(
                    self.request.0,
                    self.read.as_mut_ptr().cast(),
                    BODY_LEN as u32,
                    null_mut(),
                )
            },
            "WinHttpReadData",
        )
    }

    fn completion(&self, until: Instant, expected: &str) -> Result<Event> {
        self.signals
            .wait(until, |state| state.completion.take())
            .ok_or_else(|| format!("no {expected} callback before startup watchdog/deadline"))
    }
}

// std::net has no timed accept. Keep the Winsock wait local to the fixture
// rather than enabling another product dependency feature.
#[repr(C)]
struct PollFd {
    socket: usize,
    events: i16,
    revents: i16,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAPoll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
    fn WSAGetLastError() -> i32;
}

fn await_connection(listener: &TcpListener) -> std::io::Result<()> {
    const POLLRDNORM: i16 = 0x0100;
    let mut fd = PollFd {
        socket: listener.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    match unsafe { WSAPoll(&mut fd, 1, WATCHDOG.as_millis() as i32) } {
        -1 => Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError()
        })),
        0 => Err(std::io::Error::new(
            ErrorKind::TimedOut,
            "fixture accept watchdog",
        )),
        _ if fd.revents & POLLRDNORM != 0 => Ok(()),
        _ => Err(std::io::Error::other(format!(
            "unexpected listener events: {:#x}",
            fd.revents
        ))),
    }
}

struct Fixture {
    prefix_written: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl Fixture {
    fn start(listener: TcpListener) -> Result<Self> {
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let (release, hold) = mpsc::channel();
        let (wrote, prefix_written) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("voice-fixture".into())
            .spawn(move || {
                let run = || -> std::io::Result<()> {
                    await_connection(&listener)?;
                    let (mut socket, peer) = listener.accept()?;
                    assert!(peer.ip().is_loopback(), "unexpected fixture peer {peer}");
                    socket.set_nonblocking(false)?;
                    socket.set_read_timeout(Some(WATCHDOG))?;
                    socket.set_write_timeout(Some(WATCHDOG))?;
                    let until = Instant::now() + WATCHDOG;
                    let mut headers = Vec::new();
                    while !headers.ends_with(b"\r\n\r\n") {
                        assert!(
                            headers.len() < 4096 && Instant::now() < until,
                            "fixture headers exceeded bound"
                        );
                        let mut byte = [0];
                        socket.read_exact(&mut byte)?;
                        headers.push(byte[0]);
                    }
                    let headers = String::from_utf8_lossy(&headers).to_ascii_lowercase();
                    assert!(
                        headers.starts_with("post /voice-test http/1.1\r\n"),
                        "{headers}"
                    );
                    assert!(headers.contains(&format!("\r\ncontent-length: {}\r\n", UPLOAD.len())));
                    for forbidden in ["authorization:", "proxy-authorization:", "cookie:"] {
                        assert!(!headers.lines().any(|line| line.starts_with(forbidden)));
                    }
                    let mut upload = [0; UPLOAD.len()];
                    socket.read_exact(&mut upload)?;
                    assert_eq!(upload, UPLOAD);
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {BODY_LEN}\r\nConnection: close\r\n\r\n"
                    )?;
                    socket.write_all(PREFIX)?;
                    wrote.send(()).expect("fixture owner gone");
                    // No remaining body, shutdown or EOF until the explicit
                    // release after drain. Timeout is failure, never evidence.
                    hold.recv_timeout(FIXTURE_HOLD)
                        .expect("fixture hold watchdog");
                    assert!(
                        matches!(listener.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock),
                        "unexpected second connection"
                    );
                    Ok(())
                };
                run().map_err(|e| format!("fixture I/O: {e}"))
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            prefix_written,
            release,
            worker: Some(worker),
        })
    }

    fn finish(&mut self) -> Result<()> {
        let _ = self.release.send(());
        self.worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "fixture panicked")?
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.worker.is_some() {
            let _ = self.finish();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Cancel,
    Deadline,
}

fn stall(
    core: &mut Core,
    fixture: &Fixture,
    pending: mpsc::SyncSender<()>,
    until: Instant,
) -> Result<Stop> {
    core.send()?;
    let sent = core.completion(until, "SENDREQUEST_COMPLETE")?;
    if sent != Event::Sent {
        return Err(format!("send completion: {sent:?}"));
    }
    core.receive()?;
    let headers = core.completion(until, "HEADERS_AVAILABLE")?;
    if headers != Event::Headers {
        return Err(format!("receive completion: {headers:?}"));
    }
    fixture
        .prefix_written
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .map_err(|e| format!("fixture did not write partial body: {e}"))?;
    // The fixture wrote a prefix but owes five bytes and won't close the
    // socket. Arm a read for the full body before publishing the barrier.
    // The cancellation status for API_READ_DATA must independently confirm
    // this read was in flight at close; a short successful read is a failure.
    core.read()?;
    if Instant::now() >= until {
        return Err("action deadline elapsed before the stalled read barrier".into());
    }
    pending.send(()).map_err(|_| "test controller gone")?;
    match core.signals.wait(until, |state| {
        if let Some(event) = state.completion.take() {
            Some(Err(format!(
                "stalled read completed before close: {event:?}"
            )))
        } else {
            state.cancel.then_some(Ok(Stop::Cancel))
        }
    }) {
        Some(outcome) => outcome,
        None => Ok(Stop::Deadline),
    }
}

fn exercise(expected: Stop) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback bind");
    let port = listener.local_addr().unwrap().port();
    let signals = Arc::new(Signals::default());
    let owner_signals = signals.clone();
    let (pending, armed) = mpsc::sync_channel(1);
    let budget = if expected == Stop::Deadline {
        DEADLINE
    } else {
        WATCHDOG
    };
    let owner = thread::spawn(move || -> Result<Stop> {
        let until = Instant::now() + budget;
        let mut fixture = Fixture::start(listener)?;
        let mut request = Request::open(port, owner_signals)?;
        let outcome = stall(request.0.as_mut().unwrap(), &fixture, pending, until);
        // Only this owner closes the request. The fixture cannot release the
        // stalled socket until after drain; no FIN or quiet period is the proof.
        let last = request.drain();
        let fixture_result = fixture.finish();
        let last = last?;
        if let Err(error) = &fixture_result {
            return Err(format!("{error} (owner stage: {outcome:?})"));
        }
        let stop = outcome?;
        let cancelled = Event::Error {
            api: API_READ_DATA as usize,
            code: ERROR_WINHTTP_OPERATION_CANCELLED,
        };
        if last != Some(cancelled) {
            return Err(format!(
                "expected cancellation of pending ReadData, got {last:?}"
            ));
        }
        Ok(stop)
    });
    let barrier = armed.recv_timeout(WATCHDOG);
    if barrier.is_ok() && expected == Stop::Cancel {
        signals.cancel();
    }
    let outcome = owner.join().expect("request owner panicked");
    let actual = outcome.expect("owner must cancel/deadline, close and drain");
    barrier.expect("client never armed the stalled read");
    assert_eq!(actual, expected);
}

#[test]
fn cancel_during_pending_body_read_closes_and_drains() {
    exercise(Stop::Cancel);
}

#[test]
fn absolute_deadline_during_pending_body_read_closes_and_drains() {
    exercise(Stop::Deadline);
}
