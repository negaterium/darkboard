//! One explicit voice POST on the calling action owner. WinHTTP completion
//! callbacks only publish state. They never issue operations or close handles.
//!
//! The absolute deadline covers setup, exchange and validation. Native entry
//! points can still execute synchronously, including close. Finite WinHTTP
//! timeouts backstop network phases. Returning requires terminal callback drain;
//! a failed or missing close acknowledgement can stall the owner and must be
//! treated as a release failure by an external watchdog.

use super::{CleartextConsent, ConsentError, VoiceOrigin};
use crate::win_http::wide;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{self, size_of, size_of_val};
use std::ptr::{from_mut, from_ref, null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
use windows_sys::Win32::Networking::WinHttp::*;

const MAX_DURATION: Duration = Duration::from_secs(30);
const NATIVE_TIMEOUT_MS: i32 = 30_000;
const MAX_ASR_UPLOAD: usize = 2 * 1024 * 1024;
pub(super) const MAX_ASR_RESPONSE: usize = 24 * 1024;
pub(super) const MAX_TTS_UPLOAD: usize = 32 * 1024;
pub(super) const MAX_TTS_RESPONSE: usize = 4 * 1024 * 1024;
const MAX_SEGMENTS: usize = 16;
const WRITE_CHUNK: usize = 32 * 1024;
const READ_CHUNK: usize = 8 * 1024;
const MAX_RESPONSE_HEADERS: u32 = 8 * 1024;
const MAX_HEADER_VALUE: usize = 256;

#[derive(Clone, Copy)]
pub(super) enum PostPath {
    WhisperEnglish,
    #[allow(
        dead_code,
        reason = "The internal Kokoro adapter has no playback caller yet"
    )]
    KokoroSpeech,
    #[cfg(test)]
    Asr,
}

impl PostPath {
    fn path(self) -> &'static str {
        match self {
            // Provisional Whisper ASR Webservice 1.9.1 contract. Send the
            // already canonical WAV with encode=false to skip server re-encoding.
            Self::WhisperEnglish => "/asr?language=en&task=transcribe&output=txt&encode=false",
            Self::KokoroSpeech => "/v1/audio/speech",
            #[cfg(test)]
            Self::Asr => "/asr",
        }
    }

    fn limits(self) -> (usize, usize) {
        match self {
            Self::KokoroSpeech => (MAX_TTS_UPLOAD, MAX_TTS_RESPONSE),
            Self::WhisperEnglish => (MAX_ASR_UPLOAD, MAX_ASR_RESPONSE),
            #[cfg(test)]
            Self::Asr => (MAX_ASR_UPLOAD, MAX_ASR_RESPONSE),
        }
    }
}

pub(super) struct PostRequest<'a> {
    pub(super) origin: VoiceOrigin,
    pub(super) consent: Option<CleartextConsent>,
    pub(super) path: PostPath,
    pub(super) content_type: &'a str,
    pub(super) segments: &'a [&'a [u8]],
    pub(super) expected_content_type: &'a str,
    pub(super) response_limit: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PostError {
    Consent(ConsentError),
    InvalidRequest,
    Cancelled,
    Deadline,
    WinHttp { call: &'static str, code: u32 },
    Async { api: usize, code: u32 },
    ContextExhausted,
    UnexpectedCompletion,
    Status(u32),
    InvalidHeader(u32),
    ResponseTooLarge,
    ResponseLength,
    ResponseAllocation,
}

pub(super) struct Post {
    signals: Arc<Signals>,
    deadline: Instant,
}

/// A one-way stop signal. Only the owner holding `Post` can use WinHTTP.
#[derive(Clone)]
pub(super) struct PostCancel(Arc<Signals>);

impl PostCancel {
    pub(super) fn cancel(&self) {
        self.0.lock().cancelled = true;
        self.0.changed.notify_all();
    }

    #[cfg(test)]
    pub(super) fn wait_for_test_operation(&self, name: &'static str, timeout: Duration) {
        let state = self
            .0
            .changed
            .wait_timeout_while(self.0.lock(), timeout, |state| {
                state.started != Some(name) && !state.closed
            })
            .unwrap()
            .0;
        assert_eq!(state.started, Some(name));
        assert!(!state.closed);
    }
}

impl Post {
    pub(super) fn new(deadline: Instant) -> (Self, PostCancel) {
        let signals = Arc::new(Signals::default());
        let cancel = PostCancel(signals.clone());
        let deadline = deadline.min(Instant::now() + MAX_DURATION);
        (Self { signals, deadline }, cancel)
    }

    pub(super) fn check_active(&self) -> Result<(), PostError> {
        self.signals.lock().check(self.deadline)
    }

    #[cfg(test)]
    pub(super) fn send(self, post: PostRequest<'_>) -> Result<Vec<u8>, PostError> {
        self.send_and_decode(post, Ok)
    }

    /// Keep the original deadline and upload borrows through callback drain.
    /// The caller decodes the bounded response only after HTTP validation.
    pub(super) fn send_and_decode<T, E: From<PostError>>(
        self,
        post: PostRequest<'_>,
        decode: impl FnOnce(Vec<u8>) -> Result<T, E>,
    ) -> Result<T, E> {
        post.origin
            .require_cleartext_consent(post.consent)
            .map_err(PostError::Consent)?;
        self.check_active()?;
        let total = post.validate()?;
        let mut request = Request::open(post, &self)?;
        let result = request.exchange(total);
        request.close()?;
        // The result is only publishable after drain, with Cancel taking
        // precedence over the deadline if both have been observed.
        self.check_active()?;
        let decoded = decode(result?);
        self.check_active()?;
        decoded
    }
}

impl PostRequest<'_> {
    fn validate(&self) -> Result<u32, PostError> {
        let (upload_limit, response_limit) = self.path.limits();
        if self.segments.len() > MAX_SEGMENTS
            || !(1..=response_limit).contains(&self.response_limit)
            || !valid_header_value(self.content_type)
            || !valid_header_value(self.expected_content_type)
        {
            return Err(PostError::InvalidRequest);
        }
        self.segments
            .iter()
            .try_fold(0usize, |total, segment| total.checked_add(segment.len()))
            .filter(|total| (1..=upload_limit).contains(total))
            .map(|total| total as u32)
            .ok_or(PostError::InvalidRequest)
    }

    fn accepts_content_type(&self, value: &str) -> bool {
        if value.eq_ignore_ascii_case(self.expected_content_type) {
            return true;
        }
        if !matches!(self.path, PostPath::WhisperEnglish) {
            return false;
        }
        // Whisper's plain text may include the usual explicit UTF-8 charset.
        value
            .split_once(';')
            .is_some_and(|(media_type, parameter)| {
                media_type
                    .trim_end()
                    .eq_ignore_ascii_case(self.expected_content_type)
                    && parameter.split_once('=').is_some_and(|(name, charset)| {
                        name.trim().eq_ignore_ascii_case("charset")
                            && (charset.trim().eq_ignore_ascii_case("utf-8")
                                || charset.trim().eq_ignore_ascii_case("\"utf-8\""))
                    })
            })
    }
}

fn valid_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_HEADER_VALUE
        && value.trim() == value
        && value
            .bytes()
            .all(|byte| matches!(byte, b' '..=b'~') && byte != b',')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Completion {
    Sent,
    Written(u32),
    Headers,
    Read { buffer: usize, len: u32 },
    Error { api: usize, code: u32 },
    Invalid,
}

#[derive(Default)]
struct State {
    cancelled: bool,
    completion: Option<Completion>,
    closed: bool,
    #[cfg(test)]
    started: Option<&'static str>,
}

impl State {
    fn check(&self, deadline: Instant) -> Result<(), PostError> {
        if self.cancelled {
            return Err(PostError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(PostError::Deadline);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Signals {
    state: Mutex<State>,
    changed: Condvar,
}

impl Signals {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}

struct Registration {
    handle: usize,
    signals: Arc<Signals>,
}

// Contexts are nonzero, never-reused integers. The registry lock is held for
// every callback access, including HANDLE_CLOSING. Removing an entry joins
// those accesses. A late dispatcher finding no entry touches neither request
// state nor WinHTTP's status-info pointer. The owner never holds either mutex
// across a WinHTTP call (callbacks can run inline).
static CALLBACKS: LazyLock<Mutex<HashMap<usize, Registration>>> = LazyLock::new(Mutex::default);
static NEXT_CONTEXT: AtomicUsize = AtomicUsize::new(1);

fn registrations() -> MutexGuard<'static, HashMap<usize, Registration>> {
    CALLBACKS.lock().unwrap_or_else(|error| error.into_inner())
}

unsafe extern "system" fn callback(
    handle: *mut c_void,
    context: usize,
    status: u32,
    info: *mut c_void,
    size: u32,
) {
    let entries = registrations();
    let Some(entry) = entries.get(&context) else {
        return;
    };
    let mut state = entry.signals.lock();
    if state.closed {
        return;
    }
    if entry.handle == handle as usize && status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        state.closed = true;
    } else {
        let completion = if entry.handle != handle as usize || state.completion.is_some() {
            Completion::Invalid
        } else {
            match status {
                WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Completion::Sent,
                WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Completion::Headers,
                WINHTTP_CALLBACK_STATUS_READ_COMPLETE => Completion::Read {
                    buffer: info as usize,
                    len: size,
                },
                WINHTTP_CALLBACK_STATUS_WRITE_COMPLETE
                    if !info.is_null() && size as usize == size_of::<u32>() =>
                {
                    // This DWORD belongs to WinHTTP for the duration of this callback.
                    Completion::Written(unsafe { info.cast::<u32>().read_unaligned() })
                }
                WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
                    if !info.is_null() && size as usize == size_of::<WINHTTP_ASYNC_RESULT>() =>
                {
                    let error = unsafe { info.cast::<WINHTTP_ASYNC_RESULT>().read_unaligned() };
                    Completion::Error {
                        api: error.dwResult,
                        code: error.dwError,
                    }
                }
                _ => Completion::Invalid,
            }
        };
        state.completion = Some(completion);
    }
    entry.signals.changed.notify_all();
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void, call: &'static str) -> Result<Self, PostError> {
        if raw.is_null() {
            Err(native_error(call))
        } else {
            Ok(Self(raw))
        }
    }

    fn close(&mut self) -> Result<(), PostError> {
        let raw = mem::replace(&mut self.0, null_mut());
        if raw.is_null() {
            return Ok(());
        }
        check(unsafe { WinHttpCloseHandle(raw) }, "WinHttpCloseHandle")
    }

    fn option<T>(&self, name: u32, value: &T) -> Result<(), PostError> {
        check(
            unsafe {
                WinHttpSetOption(self.0, name, from_ref(value).cast(), size_of::<T>() as u32)
            },
            "WinHttpSetOption",
        )
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn native_error(call: &'static str) -> PostError {
    PostError::WinHttp {
        call,
        code: unsafe { GetLastError() },
    }
}

fn check(ok: i32, call: &'static str) -> Result<(), PostError> {
    if ok == 0 {
        Err(native_error(call))
    } else {
        Ok(())
    }
}

struct Request<'a> {
    handle: Handle,
    connection: Handle,
    session: Handle,
    action: &'a Post,
    context: Option<usize>,
    post: PostRequest<'a>,
    headers: Vec<u16>,
    // The address is stable, and the owner only reads completed data. This
    // allocation and the borrowed upload outlive the terminal close barrier.
    read: Box<UnsafeCell<[u8; READ_CHUNK]>>,
}

impl<'a> Request<'a> {
    fn open(post: PostRequest<'a>, action: &'a Post) -> Result<Self, PostError> {
        let host = wide(&post.origin.host.to_string());
        let headers = wide(&format!(
            "Content-Type: {}\r\nAccept: {}\r\nAccept-Encoding: identity\r\n",
            post.content_type, post.expected_content_type,
        ));
        action.signals.lock().check(action.deadline)?;
        let session = Handle::new(
            unsafe {
                WinHttpOpen(
                    wide("Darkboard Voice").as_ptr(),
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
        session.option(WINHTTP_OPTION_CONNECT_RETRIES, &1u32)?;
        session.option(
            WINHTTP_OPTION_FAILED_CONNECTION_RETRIES,
            &WINHTTP_FAILED_CONNECTION_RETRIES {
                dwMaxRetries: 0,
                dwAllowedRetryConditions: 0,
            },
        )?;
        session.option(WINHTTP_OPTION_DISABLE_GLOBAL_POOLING, &1u32)?;

        action.signals.lock().check(action.deadline)?;
        let connection = Handle::new(
            unsafe { WinHttpConnect(session.0, host.as_ptr(), post.origin.port.get(), 0) },
            "WinHttpConnect",
        )?;
        let handle = Handle::new(
            unsafe {
                WinHttpOpenRequest(
                    connection.0,
                    wide("POST").as_ptr(),
                    wide(post.path.path()).as_ptr(),
                    null(),
                    null(),
                    null(),
                    0,
                )
            },
            "WinHttpOpenRequest",
        )?;
        handle.option(
            WINHTTP_OPTION_DISABLE_FEATURE,
            &(WINHTTP_DISABLE_REDIRECTS
                | WINHTTP_DISABLE_COOKIES
                | WINHTTP_DISABLE_AUTHENTICATION
                | WINHTTP_DISABLE_KEEP_ALIVE),
        )?;
        handle.option(
            WINHTTP_OPTION_AUTOLOGON_POLICY,
            &WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH,
        )?;
        handle.option(
            WINHTTP_OPTION_MAX_RESPONSE_HEADER_SIZE,
            &MAX_RESPONSE_HEADERS,
        )?;
        handle.option(WINHTTP_OPTION_MAX_RESPONSE_DRAIN_SIZE, &0u32)?;

        let mut request = Self {
            handle,
            connection,
            session,
            action,
            context: None,
            post,
            headers,
            read: Box::new(UnsafeCell::new([0; READ_CHUNK])),
        };
        action.signals.lock().check(action.deadline)?;
        let context = NEXT_CONTEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| PostError::ContextExhausted)?;
        request
            .handle
            .option(WINHTTP_OPTION_CONTEXT_VALUE, &context)?;
        registrations().insert(
            context,
            Registration {
                handle: request.handle.0 as usize,
                signals: action.signals.clone(),
            },
        );
        let previous = unsafe {
            WinHttpSetStatusCallback(
                request.handle.0,
                Some(callback),
                // WINHTTP_CALLBACK_FLAG_HANDLES is a macro in the SDK.
                WINHTTP_CALLBACK_STATUS_HANDLE_CREATED
                    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING
                    | WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
                    | WINHTTP_CALLBACK_FLAG_WRITE_COMPLETE
                    | WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
                    | WINHTTP_CALLBACK_FLAG_READ_COMPLETE
                    | WINHTTP_CALLBACK_FLAG_REQUEST_ERROR,
                0,
            )
        };
        // windows-sys represents the SDK's (WINHTTP_STATUS_CALLBACK)-1 as
        // Some(fn). None means success on a new handle with no prior callback.
        if previous.is_some_and(|function| function as usize == usize::MAX) {
            let error = native_error("WinHttpSetStatusCallback");
            registrations().remove(&context);
            return Err(error);
        }
        request.context = Some(context);
        Ok(request)
    }

    fn close(&mut self) -> Result<(), PostError> {
        let closed = self.handle.close();
        if let Some(context) = self.context.take() {
            // WinHttpCloseHandle alone is not a buffer-release acknowledgement.
            // If it fails, or Windows never posts HANDLE_CLOSING, there is no
            // safe reclaim path. Retain the owner and all memory even then.
            let signals = &self.action.signals;
            let mut state = signals.lock();
            while !state.closed {
                state = signals
                    .changed
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
            drop(state);
            registrations().remove(&context);
        }
        let connection = self.connection.close();
        let session = self.session.close();
        closed.and(connection).and(session)
    }

    fn operation(
        &self,
        name: &'static str,
        call: impl FnOnce(*mut c_void) -> i32,
    ) -> Result<Completion, PostError> {
        let signals = &self.action.signals;
        signals.lock().check(self.action.deadline)?;
        // FALSE reports an immediate error. TRUE still requires the callback,
        // even if the operation completed and called back before returning.
        check(call(self.handle.0), name)?;
        let mut state = signals.lock();
        #[cfg(test)]
        {
            state.started = Some(name);
            signals.changed.notify_all();
        }
        loop {
            state.check(self.action.deadline)?;
            if let Some(completion) = state.completion.take() {
                return match completion {
                    Completion::Error { api, code } => Err(PostError::Async { api, code }),
                    _ => Ok(completion),
                };
            }
            let remaining = self
                .action
                .deadline
                .saturating_duration_since(Instant::now());
            state = signals
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }

    fn exchange(&self, total: u32) -> Result<Vec<u8>, PostError> {
        let context = self.context.ok_or(PostError::UnexpectedCompletion)?;
        let sent = self.operation("WinHttpSendRequest", |handle| unsafe {
            // No optional payload with SendRequest. Upload is done entirely
            // with WriteData and WinHTTP derives Content-Length from `total`.
            WinHttpSendRequest(
                handle,
                self.headers.as_ptr(),
                (self.headers.len() - 1) as u32,
                null(),
                0,
                total,
                context,
            )
        })?;
        if sent != Completion::Sent {
            return Err(PostError::UnexpectedCompletion);
        }
        for segment in self.post.segments {
            for chunk in segment.chunks(WRITE_CHUNK) {
                let expected = chunk.len() as u32;
                let written = self.operation("WinHttpWriteData", |handle| unsafe {
                    WinHttpWriteData(handle, chunk.as_ptr().cast(), expected, null_mut())
                })?;
                if written != Completion::Written(expected) {
                    return Err(PostError::UnexpectedCompletion);
                }
            }
        }
        let received = self.operation("WinHttpReceiveResponse", |handle| unsafe {
            WinHttpReceiveResponse(handle, null_mut())
        })?;
        if received != Completion::Headers {
            return Err(PostError::UnexpectedCompletion);
        }
        let length = self.validate_response()?;
        self.read_body(length)
    }

    fn header(&self, field: u32) -> Result<Option<String>, PostError> {
        let mut buffer = [0u16; MAX_HEADER_VALUE + 1];
        let mut size = size_of_val(&buffer) as u32;
        let mut index = 0;
        let ok = unsafe {
            WinHttpQueryHeaders(
                self.handle.0,
                field,
                null(),
                buffer.as_mut_ptr().cast(),
                &mut size,
                &mut index,
            )
        };
        if ok == 0 {
            return match unsafe { GetLastError() } {
                ERROR_WINHTTP_HEADER_NOT_FOUND => Ok(None),
                ERROR_INSUFFICIENT_BUFFER => Err(PostError::InvalidHeader(field)),
                code => Err(PostError::WinHttp {
                    call: "WinHttpQueryHeaders",
                    code,
                }),
            };
        }
        let mut next_size = 0;
        let next = unsafe {
            WinHttpQueryHeaders(
                self.handle.0,
                field,
                null(),
                null_mut(),
                &mut next_size,
                &mut index,
            )
        };
        if next != 0 || unsafe { GetLastError() } != ERROR_WINHTTP_HEADER_NOT_FOUND {
            return Err(PostError::InvalidHeader(field));
        }
        let units = size as usize / size_of::<u16>();
        if !size.is_multiple_of(2) || units > MAX_HEADER_VALUE {
            return Err(PostError::InvalidHeader(field));
        }
        let value =
            String::from_utf16(&buffer[..units]).map_err(|_| PostError::InvalidHeader(field))?;
        if !valid_header_value(&value) {
            return Err(PostError::InvalidHeader(field));
        }
        Ok(Some(value))
    }

    fn validate_response(&self) -> Result<Option<usize>, PostError> {
        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        check(
            unsafe {
                WinHttpQueryHeaders(
                    self.handle.0,
                    WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                    null(),
                    from_mut(&mut status).cast(),
                    &mut size,
                    null_mut(),
                )
            },
            "WinHttpQueryHeaders(status)",
        )?;
        if status != 200 {
            return Err(PostError::Status(status));
        }
        if !self
            .header(WINHTTP_QUERY_CONTENT_TYPE)?
            .is_some_and(|value| self.post.accepts_content_type(&value))
        {
            return Err(PostError::InvalidHeader(WINHTTP_QUERY_CONTENT_TYPE));
        }
        if self
            .header(WINHTTP_QUERY_CONTENT_ENCODING)?
            .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
        {
            return Err(PostError::InvalidHeader(WINHTTP_QUERY_CONTENT_ENCODING));
        }
        let length = self.header(WINHTTP_QUERY_CONTENT_LENGTH)?;
        if self
            .header(WINHTTP_QUERY_TRANSFER_ENCODING)?
            .is_some_and(|value| length.is_some() || !value.eq_ignore_ascii_case("chunked"))
        {
            return Err(PostError::InvalidHeader(WINHTTP_QUERY_TRANSFER_ENCODING));
        }
        if let Some(length) = length {
            if !length.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(PostError::InvalidHeader(WINHTTP_QUERY_CONTENT_LENGTH));
            }
            let length = length
                .parse::<usize>()
                .map_err(|_| PostError::ResponseTooLarge)?;
            if length > self.post.response_limit {
                return Err(PostError::ResponseTooLarge);
            }
            return Ok(Some(length));
        }
        Ok(None)
    }

    fn read_body(&self, length: Option<usize>) -> Result<Vec<u8>, PostError> {
        let limit = length.unwrap_or(self.post.response_limit);
        let mut body = Vec::new();
        body.try_reserve_exact(limit)
            .map_err(|_| PostError::ResponseAllocation)?;
        let buffer = self.read.get().cast::<u8>();
        loop {
            let remaining = limit - body.len();
            // Read at most one byte past the budget to detect overflow on
            // responses without a length. Never append beyond the allocation.
            let requested = (remaining + 1).min(READ_CHUNK) as u32;
            let completion = self.operation("WinHttpReadData", |handle| unsafe {
                WinHttpReadData(handle, buffer.cast(), requested, null_mut())
            })?;
            match completion {
                Completion::Read { len: 0, .. } if length.is_none() || remaining == 0 => {
                    return Ok(body);
                }
                Completion::Read { len: 0, .. } => return Err(PostError::ResponseLength),
                Completion::Read {
                    buffer: address,
                    len,
                } if address == buffer as usize && len <= requested => {
                    if len as usize > remaining {
                        return Err(if length.is_some() {
                            PostError::ResponseLength
                        } else {
                            PostError::ResponseTooLarge
                        });
                    }
                    // READ_COMPLETE transfers use of the buffer back to the
                    // owner. No next operation starts until the copy finishes.
                    body.extend_from_slice(unsafe {
                        std::slice::from_raw_parts(buffer, len as usize)
                    });
                }
                _ => return Err(PostError::UnexpectedCompletion),
            }
        }
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        // Also drain on unwinding, before dropping any borrowed or pinned data.
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests;
