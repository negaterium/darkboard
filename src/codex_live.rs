//! Optional worker-owned Codex app-server adapter.
//!
//! The adapter deliberately keeps the CLI process, stdin/stdout pipes, and
//! JSON-RPC state off the Slint thread. It implements the small safe slice
//! needed for the first independent dashboard POC: connect, start a thread,
//! stream assistant deltas, stop, and start a new chat. Unsupported approval
//! requests are rejected explicitly instead of being auto-accepted.

use crate::codex::{
    CodexMode, InboundMessage, MAX_TRANSCRIPT_CHARS, bound_error, bound_model, bound_prompt,
    bound_reasoning, bound_transcript, error_text, notification_line, parse_inbound, rpc_line,
};
use crate::codex_history::History;
pub use crate::codex_history::HistoryEntry;
use crate::ai_attachments::{Attachment, AttachmentKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command as ProcessCommand, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_REASONING_OPTIONS: usize = 8;
const MAX_PROTOCOL_LINE_BYTES: usize = 2 * 1024 * 1024;


const MAX_CODEX_PREFERENCES_BYTES: u64 = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    pub model: String,
    pub reasoning: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            model: "default".into(),
            reasoning: "default".into(),
        }
    }
}

impl Preferences {
    pub fn load(path: &Path) -> io::Result<Self> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if metadata.len() > MAX_CODEX_PREFERENCES_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Codex preferences exceed their size limit",
            ));
        }
        let mut preferences: Self = serde_json::from_slice(&fs::read(path)?)?;
        preferences.model = normalize_model(&preferences.model);
        preferences.reasoning = normalize_reasoning(&preferences.reasoning);
        Ok(preferences)
    }

    pub fn set_model(&mut self, model: &str) {
        self.model = normalize_model(model);
    }

    pub fn set_reasoning(&mut self, reasoning: &str) {
        self.reasoning = normalize_reasoning(reasoning);
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
        let sanitized = Self {
            model: normalize_model(&self.model),
            reasoning: normalize_reasoning(&self.reasoning),
        };
        let result = (|| {
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temporary)?;
            serde_json::to_writer(&mut file, &sanitized).map_err(io::Error::other)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

fn normalize_model(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("default") {
        "default".into()
    } else {
        bound_model(value).unwrap_or_else(|| "default".into())
    }
}

fn normalize_reasoning(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("default") {
        "default".into()
    } else {
        bound_reasoning(value).unwrap_or_else(|| "default".into())
    }
}

#[derive(Clone, Debug)]
pub enum CodexWorkerEvent {
    Status(String),
    Transcript(Vec<CodexChatMessage>),
    History {
        entries: Vec<HistoryEntry>,
        selected: Option<String>,
    },
    Busy(bool),
    TurnCompleted,
    Connected(bool),
    Model(String),
    Models(Vec<String>),
    LoginUrl(String),
    ReasoningOptions {
        options: Vec<String>,
        default: Option<String>,
    },
    Approval {
        request_id: u64,
        detail: String,
    },
    Error(String),
}

const MAX_QUEUED_EVENTS: usize = 64;

type EventNotifier = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Default)]
struct WorkerEvents {
    pending: Mutex<PendingEvents>,
    space_available: Condvar,
    notifier: Mutex<Option<EventNotifier>>,
    wake_pending: AtomicBool,
}

#[derive(Default)]
struct PendingEvents {
    ordered: VecDeque<CodexWorkerEvent>,
    streamed_transcript: Option<Vec<CodexChatMessage>>,
    closed: bool,
}

impl WorkerEvents {
    fn send(&self, event: CodexWorkerEvent) {
        let mut pending = self.pending.lock().unwrap();
        pending = self
            .space_available
            .wait_while(pending, |pending| {
                let needed = 1 + usize::from(pending.streamed_transcript.is_some());
                !pending.closed && pending.ordered.len() + needed > MAX_QUEUED_EVENTS
            })
            .unwrap();
        if pending.closed {
            return;
        }
        // Keep the latest reply visible before the next control event, e.g. Busy(false).
        if let Some(transcript) = pending.streamed_transcript.take() {
            pending
                .ordered
                .push_back(CodexWorkerEvent::Transcript(transcript));
        }
        pending.ordered.push_back(event);
        drop(pending);
        self.request_wakeup();
    }

    fn stream_transcript(&self, transcript: &[CodexChatMessage]) {
        let mut pending = self.pending.lock().unwrap();
        if pending.closed {
            return;
        }
        // Deltas only change the last row unless older rows had to be pruned.
        if let Some(previous) = &mut pending.streamed_transcript
            && previous.len() == transcript.len()
            && let (Some(previous), Some(reply)) = (previous.last_mut(), transcript.last())
        {
            previous.body.clone_from(&reply.body);
        } else {
            pending.streamed_transcript = Some(transcript.to_vec());
        }
        drop(pending);
        self.request_wakeup();
    }

    fn try_recv(&self) -> Option<CodexWorkerEvent> {
        let mut pending = self.pending.lock().unwrap();
        if let Some(event) = pending.ordered.pop_front() {
            self.space_available.notify_one();
            Some(event)
        } else {
            pending
                .streamed_transcript
                .take()
                .map(CodexWorkerEvent::Transcript)
        }
    }

    fn set_notifier(&self, notifier: impl Fn() -> bool + Send + Sync + 'static) {
        *self.notifier.lock().unwrap() = Some(Arc::new(notifier));
        self.request_wakeup();
    }

    fn finish_wakeup(&self) {
        self.wake_pending.store(false, Ordering::Release);
        if self.has_pending() {
            self.request_wakeup();
        }
    }

    fn has_pending(&self) -> bool {
        let pending = self.pending.lock().unwrap();
        !pending.ordered.is_empty() || pending.streamed_transcript.is_some()
    }

    fn request_wakeup(&self) {
        if !self.has_pending() {
            return;
        }
        if self.wake_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let notifier = self.notifier.lock().unwrap().clone();
        let Some(notifier) = notifier else {
            self.wake_pending.store(false, Ordering::Release);
            return;
        };
        if !notifier() {
            self.wake_pending.store(false, Ordering::Release);
        }
    }

    fn close(&self) {
        self.pending.lock().unwrap().closed = true;
        self.space_available.notify_all();
    }
}

#[derive(Clone, Debug)]
struct Prompt {
    text: String,
    mode: CodexMode,
    workspace: PathBuf,
    reasoning: Option<String>,
    attachments: Vec<Attachment>,
}

#[derive(Debug)]
enum Command {
    Connect,
    Login,
    Prompt(Prompt),
    NewChat,
    SelectChat(String),
    RemoveChat(String),
    Stop,
    SetModel(Option<String>),
    Approve(bool),
    Shutdown,
    StdoutLine(String),
    ProtocolError(String),
    ProcessExited(u64),
}

#[derive(Clone, Copy, Debug)]
enum PendingRequest {
    Initialize,
    AccountRead,
    AccountLoginStart,
    ModelList,
    ThreadStart,
    ThreadResume,
    TurnStart,
    Interrupt,
}

pub struct CodexWorker {
    command_tx: SyncSender<Command>,
    events: Arc<WorkerEvents>,
    join: Option<JoinHandle<()>>,
}

impl CodexWorker {
    pub fn start() -> io::Result<Self> {
        Self::start_worker(None, None)
    }

    pub fn start_with_history(path: PathBuf) -> io::Result<Self> {
        Self::start_worker(Some(path), None)
    }

    pub fn start_with_history_and_preferences(
        path: PathBuf,
        preferences: Preferences,
    ) -> io::Result<Self> {
        let model_override = if preferences.model == "default" {
            None
        } else {
            bound_model(&preferences.model)
        };
        Self::start_worker(Some(path), model_override)
    }

    fn start_worker(
        history_path: Option<PathBuf>,
        model_override: Option<String>,
    ) -> io::Result<Self> {
        let (command_tx, command_rx) = mpsc::sync_channel(32);
        let events = Arc::new(WorkerEvents::default());
        let worker_events = Arc::clone(&events);
        let worker_command_tx = command_tx.clone();
        let join = thread::Builder::new()
            .name("darkboard-codex".to_string())
            .spawn(move || {
                run_worker(
                    command_rx,
                    worker_events,
                    worker_command_tx,
                    history_path,
                    model_override,
                )
            })?;
        Ok(Self {
            command_tx,
            events,
            join: Some(join),
        })
    }

    pub fn request_connect(&self) -> Result<(), CodexRequestError> {
        self.request(Command::Connect)
    }

    pub fn request_login(&self) -> Result<(), CodexRequestError> {
        self.request(Command::Login)
    }

    pub fn request_prompt(
        &self,
        text: &str,
        mode: CodexMode,
        workspace: PathBuf,
        reasoning: &str,
    ) -> Result<(), CodexRequestError> {
        self.request_prompt_with_attachments(text, mode, workspace, reasoning, &[])
    }

    pub fn request_prompt_with_attachments(
        &self,
        text: &str,
        mode: CodexMode,
        workspace: PathBuf,
        reasoning: &str,
        attachments: &[Attachment],
    ) -> Result<(), CodexRequestError> {
        let text = bound_prompt(text).unwrap_or_default();
        self.request(Command::Prompt(Prompt {
            text,
            mode,
            workspace,
            reasoning: bound_reasoning(reasoning),
            attachments: attachments.to_vec(),
        }))
    }
    pub fn request_new_chat(&self) -> Result<(), CodexRequestError> {
        self.request(Command::NewChat)
    }

    pub fn request_select_chat(&self, id: String) -> Result<(), CodexRequestError> {
        self.request(Command::SelectChat(id))
    }

    pub fn request_remove_chat(&self, id: String) -> Result<(), CodexRequestError> {
        self.request(Command::RemoveChat(id))
    }

    pub fn request_stop(&self) -> Result<(), CodexRequestError> {
        self.request(Command::Stop)
    }

    pub fn request_model(&self, value: &str) -> Result<(), CodexRequestError> {
        let value = value.trim();
        let model = if value.is_empty() || value.eq_ignore_ascii_case("default") {
            None
        } else {
            Some(bound_model(value).ok_or(CodexRequestError::InvalidModel)?)
        };
        self.request(Command::SetModel(model))
    }

pub fn request_approval(&self, accept: bool) -> Result<(), CodexRequestError> {
        self.request(Command::Approve(accept))
    }

    fn request(&self, command: Command) -> Result<(), CodexRequestError> {
        match self.command_tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(CodexRequestError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(CodexRequestError::Closed),
        }
    }

    pub fn try_recv(&self) -> Option<CodexWorkerEvent> {
        self.events.try_recv()
    }

    pub fn set_event_notifier(&self, notifier: impl Fn() -> bool + Send + Sync + 'static) {
        self.events.set_notifier(notifier);
    }

    pub fn finish_event_wakeup(&self) {
        self.events.finish_wakeup();
    }
}

impl Drop for CodexWorker {
    fn drop(&mut self) {
        // The worker may be waiting for output space while the UI is shutting down.
        self.events.close();
        let _ = self.command_tx.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexRequestError {
    Busy,
    Closed,
    InvalidPrompt,
    InvalidModel,
}

#[derive(Default)]
struct WorkerState {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    pending: HashMap<u64, PendingRequest>,
    next_id: u64,
    ready: bool,
    signed_in: bool,
    model: Option<String>,
    server_model: Option<String>,
    models: Vec<Value>,
    model_override: Option<String>,
    reasoning_options: Vec<String>,
    reasoning_default: Option<String>,
    login_requested: bool,
    reconnect_after_login: bool,
    process_generation: u64,
    thread_id: Option<String>,
    conversation_id: Option<String>,
    history: History,
    turn_id: Option<String>,
    pending_prompt: Option<Prompt>,
pending_approval: Option<u64>,
    transcript: Vec<CodexChatMessage>,
    shutdown: bool,
}

fn run_worker(
    command_rx: Receiver<Command>,
    event_tx: Arc<WorkerEvents>,
    command_tx: SyncSender<Command>,
    history_path: Option<PathBuf>,
    model_override: Option<String>,
) {
    let mut state = WorkerState {
        model_override,
        ..WorkerState::default()
    };
    if let Some(path) = history_path {
        match History::load(path) {
            Ok(history) => state.history = history,
            Err(error) => emit_error(&event_tx, &format!("Could not load Codex history: {error}")),
        }
    }
    emit_history(&state, &event_tx);
    while !state.shutdown {
        match command_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(command) => handle_command(command, &mut state, &event_tx, &command_tx),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if state.reconnect_after_login && !state.shutdown {
                    state.reconnect_after_login = false;
                    restart_after_login(&mut state, &event_tx, &command_tx);
                }
                if let Some(child) = state.child.as_mut()
                    && let Ok(Some(_)) = child.try_wait()
                {
                    let generation = state.process_generation;
                    handle_command(
                        Command::ProcessExited(generation),
                        &mut state,
                        &event_tx,
                        &command_tx,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stop_process(&mut state);
}

fn handle_command(
    command: Command,
    state: &mut WorkerState,
    event_tx: &WorkerEvents,
    command_tx: &SyncSender<Command>,
) {
    match command {
        Command::Connect => {
            if state.child.is_some() {
                emit_status(event_tx, "Codex · already connected");
            } else {
                start_process(state, event_tx, command_tx);
            }
        }
        Command::Login => {
            state.login_requested = true;
            if state.child.is_none() {
                start_process(state, event_tx, command_tx);
            } else if state.ready {
                request_login(state, event_tx);
            } else {
                emit_status(event_tx, "Codex · connecting for sign in");
            }
        }
        Command::Prompt(prompt) => {
            if state.turn_id.is_some() || state.pending_prompt.is_some() {
                emit_error(event_tx, "Codex is already working");
            } else if prompt.text.is_empty() && prompt.attachments.is_empty() {
                emit_error(event_tx, "Enter a prompt or attach an image before sending");
            } else {
                state.pending_prompt = Some(prompt);
                if state.child.is_none() {
                    start_process(state, event_tx, command_tx);
                } else {
                    try_start_pending_prompt(state, event_tx);
                }
            }
        }
        Command::NewChat => {
            if has_inflight_turn(state) {
                return;
            }
            reset_conversation(state, event_tx);
            emit_history(state, event_tx);
            emit_status(event_tx, "Codex · new chat");
        }
        Command::SelectChat(id) => {
            if has_inflight_turn(state) || state.conversation_id.as_deref() == Some(&id) {
                return;
            }
            if let Some(conversation) = state.history.get(&id).cloned() {
                reset_conversation(state, event_tx);
                state.conversation_id = Some(conversation.id);
                state.transcript = conversation.messages;
                emit_history(state, event_tx);
                emit_transcript(state, event_tx);
                emit_status(event_tx, "Codex · conversation opened");
            }
        }
        Command::RemoveChat(id) => {
            if has_inflight_turn(state) {
                return;
            }
            let was_selected = state.conversation_id.as_deref() == Some(id.as_str());
            let result = state.history.remove(&id);
            if was_selected {
                state.conversation_id = None;
                reset_conversation(state, event_tx);
            }
            emit_history(state, event_tx);
            if let Err(error) = result {
                emit_error(event_tx, &format!("Could not save Codex history: {error}"));
            } else {
                emit_status(event_tx, "Codex · removed from Darkboard history");
            }
        }
        Command::Stop => {
            if let (Some(thread_id), Some(turn_id)) =
                (state.thread_id.clone(), state.turn_id.clone())
            {
                let _ = send_rpc(
                    state,
                    event_tx,
                    "turn/interrupt",
                    json!({"threadId": thread_id, "turnId": turn_id}),
                    PendingRequest::Interrupt,
                );
                emit_status(event_tx, "Codex · stopping");
            } else {
                state.pending_prompt = None;
                event_tx.send(CodexWorkerEvent::Busy(false));
                emit_status(event_tx, "Codex · ready");
            }
        }
        Command::SetModel(model) => {
            state.model_override = model;
            state.model = state
                .model_override
                .clone()
                .or_else(|| state.server_model.clone());
            let selected = state.model.as_deref().unwrap_or("default");
            event_tx.send(CodexWorkerEvent::Model(selected.to_string()));
            let (options, default) = state
                .models
                .iter()
                .find(|model| model_id(model) == Some(selected))
                .map(reasoning_catalog)
                .unwrap_or_default();
            state.reasoning_options = options.clone();
            state.reasoning_default = default.clone();
            event_tx.send(CodexWorkerEvent::ReasoningOptions { options, default });
            if state.thread_id.is_some() {
                emit_status(
                    event_tx,
                    &format!("Codex · model set · {selected} · applies to next turn"),
                );
            } else {
                emit_status(event_tx, &format!("Codex · model set · {selected}"));
            }
        }
        Command::Approve(accept) => {
            respond_to_approval(state, accept, event_tx);
        }
        Command::Shutdown => {
            respond_to_approval(state, false, event_tx);
            state.shutdown = true;
        }
        Command::StdoutLine(line) => handle_line(line, state, event_tx),
        Command::ProtocolError(message) => emit_error(event_tx, &message),
        Command::ProcessExited(generation) => {
            // A reader can report EOF after a reconnect has already started a
            // new process. Ignore that stale notification instead of tearing
            // down the replacement connection.
            if !state.shutdown && generation == state.process_generation && state.child.is_some() {
                if state.reconnect_after_login {
                    state.reconnect_after_login = false;
                    restart_after_login(state, event_tx, command_tx);
                    return;
                }
                stop_process(state);
                state.ready = false;
                state.signed_in = false;
                state.thread_id = None;
                state.pending_prompt = None;
                state.turn_id = None;
                state.pending_approval = None;
                state.pending.clear();
                state.login_requested = false;
                state.reconnect_after_login = false;
                state.reasoning_options.clear();
                state.reasoning_default = None;
                event_tx.send(CodexWorkerEvent::ReasoningOptions {
                    options: Vec::new(),
                    default: None,
                });
                event_tx.send(CodexWorkerEvent::Busy(false));
                event_tx.send(CodexWorkerEvent::Connected(false));
                emit_error(event_tx, "Codex disconnected; reconnect to continue");
            }
        }
    }
}

fn start_process(
    state: &mut WorkerState,
    event_tx: &WorkerEvents,
    command_tx: &SyncSender<Command>,
) -> bool {
    state.process_generation = state.process_generation.saturating_add(1);
    let generation = state.process_generation;
    let executable = resolve_executable().unwrap_or_else(|| "codex".to_string());
    let mut command = ProcessCommand::new(executable);
    command
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The Codex app-server is a background JSON-RPC child. Keep its console
    // hidden on Windows while retaining stdin/stdout/stderr for the protocol.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let Ok(mut child) = command.spawn() else {
        emit_error(
            event_tx,
            "Codex CLI not found; install the official Codex CLI or add it to PATH",
        );
        state.pending_prompt = None;
        return false;
    };
    let Some(stdout) = child.stdout.take() else {
        emit_error(event_tx, "Codex did not expose a stdout pipe");
        let _ = child.kill();
        state.pending_prompt = None;
        return false;
    };
    let Some(stdin) = child.stdin.take() else {
        emit_error(event_tx, "Codex did not expose a stdin pipe");
        let _ = child.kill();
        state.pending_prompt = None;
        return false;
    };
    let reader_tx = command_tx.clone();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            match read_bounded_line(&mut reader) {
                Ok(Some(line)) => {
                    if reader_tx.send(Command::StdoutLine(line)).is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = reader_tx.send(Command::ProtocolError(bound_error(&format!(
                        "Codex protocol stream error: {error}"
                    ))));
                    break;
                }
            }
        }
        let _ = reader_tx.send(Command::ProcessExited(generation));
    });
    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut sink = io::sink();
            let _ = io::copy(&mut reader, &mut sink);
        });
    }
    state.child = Some(child);
    state.stdin = Some(stdin);
    state.ready = false;
    state.signed_in = false;
    state.model = None;
    state.server_model = None;
    state.models.clear();
    event_tx.send(CodexWorkerEvent::Models(Vec::new()));
    state.reasoning_options.clear();
    state.reasoning_default = None;
    state.pending.clear();
    event_tx.send(CodexWorkerEvent::ReasoningOptions {
        options: Vec::new(),
        default: None,
    });
    emit_status(event_tx, "Codex · connecting");
    if send_rpc(
        state,
        event_tx,
        "initialize",
        json!({
            "clientInfo": {
                "name": "darkboard",
                "title": "Darkboard",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
        PendingRequest::Initialize,
    )
    .is_err()
    {
        stop_process(state);
        return false;
    }
    true
}

fn resolve_executable() -> Option<String> {
    if let Ok(configured) = std::env::var("DARKBOARD_CODEX_EXECUTABLE") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return Some(configured.to_string());
        }
    }
    #[cfg(windows)]
    {
        let output = ProcessCommand::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-AppxPackage -Name OpenAI.Codex | Select-Object -First 1 -ExpandProperty InstallLocation",
            ])
            .output()
            .ok()?;
        let install_location = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !install_location.is_empty() {
            let packaged = PathBuf::from(install_location)
                .join("app")
                .join("resources")
                .join("codex.exe");
            if packaged.is_file() {
                return Some(packaged.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn handle_line(line: String, state: &mut WorkerState, event_tx: &WorkerEvents) {
    let message = match parse_inbound(&line) {
        Ok(message) => message,
        Err(error) => {
            emit_error(event_tx, &format!("Codex protocol error: {error}"));
            return;
        }
    };
    match message {
        InboundMessage::Response { id, result, error } => {
            let Some(kind) = state.pending.remove(&id) else {
                return;
            };
            if let Some(error) = error {
                emit_error(event_tx, &error);
                if matches!(
                    kind,
                    PendingRequest::TurnStart
                        | PendingRequest::ThreadStart
                        | PendingRequest::ThreadResume
                ) {
                    state.pending_prompt = None;
                    event_tx.send(CodexWorkerEvent::Busy(false));
                }
                return;
            }
            handle_response(kind, result.unwrap_or_else(|| json!({})), state, event_tx);
        }
        InboundMessage::Notification { method, params } => {
            handle_notification(&method, &params, state, event_tx);
        }
        InboundMessage::Request { id, method, params } => {
            if matches!(
                method.as_str(),
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
            ) {
                if state.pending_approval.is_some() {
                    reject_request(state, id, "Another approval is already pending");
                } else {
                    state.pending_approval = Some(id);
                    let detail = params
                        .get("command")
                        .and_then(Value::as_str)
                        .or_else(|| params.get("reason").and_then(Value::as_str))
                        .map(str::to_string)
                        .unwrap_or_else(|| params.to_string());
                    event_tx.send(CodexWorkerEvent::Approval {
                        request_id: id,
                        detail: crate::codex::bound_error(&detail),
                    });
                    emit_status(event_tx, "Codex · approval needed");
                }
            } else {
                let message = format!("Unsupported Codex request: {method}");
                emit_error(event_tx, &message);
                reject_request(state, id, &message);
            }
        }
    }
}

fn handle_response(
    kind: PendingRequest,
    result: Value,
    state: &mut WorkerState,
    event_tx: &WorkerEvents,
) {
    match kind {
        PendingRequest::Initialize => {
            state.ready = true;
            let _ = write_line(state, &notification_line("initialized", json!({})));
            let _ = send_rpc(
                state,
                event_tx,
                "account/read",
                json!({"refreshToken": false}),
                PendingRequest::AccountRead,
            );
            event_tx.send(CodexWorkerEvent::Connected(true));
        }
        PendingRequest::AccountRead => {
            state.signed_in = result.get("account").is_some_and(|value| !value.is_null());
            if !state.signed_in {
                state.model = None;
            }
            if state.signed_in {
                let _ = send_rpc(
                    state,
                    event_tx,
                    "model/list",
                    json!({}),
                    PendingRequest::ModelList,
                );
                emit_status(event_tx, "Codex · connected");
            } else if state.login_requested {
                request_login(state, event_tx);
            } else {
                emit_status(event_tx, "Codex · sign in through the official CLI");
                try_start_pending_prompt(state, event_tx);
            }
        }
        PendingRequest::AccountLoginStart => {
            state.login_requested = false;
            let Some(url) = result.get("authUrl").and_then(Value::as_str) else {
                emit_error(event_tx, "Codex sign-in did not return a browser URL");
                return;
            };
            if !url.starts_with("https://") {
                emit_error(event_tx, "Codex sign-in returned an unsafe browser URL");
                return;
            }
            event_tx.send(CodexWorkerEvent::LoginUrl(url.to_string()));
            emit_status(event_tx, "Codex · complete sign in in your browser");
        }
        PendingRequest::ModelList => {
            state.models = result
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let models = Some(&state.models);
            state.server_model = models.and_then(|models| {
                models
                    .iter()
                    .find(|model| model.get("isDefault").and_then(Value::as_bool) == Some(true))
                    .or_else(|| models.first())
                    .and_then(model_id)
                    .map(str::to_string)
            });
            state.model = state
                .model_override
                .clone()
                .or_else(|| state.server_model.clone());
            let selected = models.and_then(|models| {
                state
                    .model
                    .as_deref()
                    .and_then(|selected| {
                        models
                            .iter()
                            .find(|model| model_id(model) == Some(selected))
                    })
                    .or_else(|| {
                        models.iter().find(|model| {
                            model.get("isDefault").and_then(Value::as_bool) == Some(true)
                        })
                    })
                    .or_else(|| models.first())
            });
            let (reasoning_options, reasoning_default) =
                selected.map(reasoning_catalog).unwrap_or_default();
            state.reasoning_options = reasoning_options.clone();
            state.reasoning_default = reasoning_default.clone();
            event_tx.send(CodexWorkerEvent::Model(
                state.model.as_deref().unwrap_or("default").to_string(),
            ));
            event_tx.send(CodexWorkerEvent::ReasoningOptions {
                options: reasoning_options,
                default: reasoning_default,
            });
            let model_ids = state
                .models
                .iter()
                .filter_map(model_id)
                .map(str::to_owned)
                .collect();
            event_tx.send(CodexWorkerEvent::Models(model_ids));
            let status = state.model.as_deref().map_or_else(
                || "Codex · ready".to_string(),
                |model| format!("Codex · ready · {model}"),
            );
            emit_status(event_tx, &status);
            try_start_pending_prompt(state, event_tx);
        }
        PendingRequest::ThreadStart | PendingRequest::ThreadResume => {
            let thread_id = result
                .get("thread")
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(thread_id) = thread_id {
                state.conversation_id = Some(thread_id.clone());
                state.thread_id = Some(thread_id);
                start_turn(state, event_tx);
            } else {
                state.pending_prompt = None;
                event_tx.send(CodexWorkerEvent::Busy(false));
                emit_error(event_tx, "Codex did not return a conversation ID");
            }
        }
        PendingRequest::TurnStart => {
            state.turn_id = result
                .get("turn")
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        PendingRequest::Interrupt => {}
    }
}

fn handle_notification(
    method: &str,
    params: &Value,
    state: &mut WorkerState,
    event_tx: &WorkerEvents,
) {
    if matches!(
        method,
        "item/agentMessage/delta" | "turn/started" | "turn/completed" | "item/started"
    ) && let Some(thread) = params.get("threadId").and_then(Value::as_str)
        && state.thread_id.as_deref() != Some(thread)
    {
        return;
    }
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                append_transcript(state, delta, event_tx);
            }
        }
        "turn/started" => {
            state.turn_id = params
                .get("turn")
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            event_tx.send(CodexWorkerEvent::Busy(true));
            emit_status(event_tx, "Codex · working");
        }
        "turn/completed" => {
            let turn = params.get("turn");
            let completed_id = turn.and_then(|turn| turn.get("id")).and_then(Value::as_str);
            if let (Some(active_id), Some(completed_id)) = (state.turn_id.as_deref(), completed_id)
                && active_id != completed_id
            {
                return;
            }
            let had_active_turn = state.turn_id.take().is_some();
            state.pending_prompt = None;
            state.pending_approval = None;
            let save_result = if let Some(id) = &state.conversation_id {
                state.history.record(
                    id,
                    state.model.as_deref().unwrap_or("Codex"),
                    &state.transcript,
                )
            } else {
                Ok(())
            };
            emit_history(state, event_tx);
            event_tx.send(CodexWorkerEvent::Busy(false));
            let status = turn.and_then(|turn| turn.get("status")).and_then(Value::as_str);
            let error = turn
                .and_then(|turn| turn.get("error"))
                .filter(|value| !value.is_null())
                .map(error_text);
            if let Some(error) = error {
                emit_error(event_tx, &error);
            } else if status == Some("failed") {
                emit_error(event_tx, "Codex turn failed");
            } else if let Err(error) = save_result {
                emit_error(event_tx, &format!("Could not save Codex history: {error}"));
            } else {
                if had_active_turn && status == Some("completed") {
                    event_tx.send(CodexWorkerEvent::TurnCompleted);
                }
                emit_status(
                    event_tx,
                    if status == Some("interrupted") {
                        "Codex · stopped"
                    } else {
                        "Codex · ready"
                    },
                );
            }
        }
        "error" => {
            let message = params
                .get("error")
                .map(error_text)
                .unwrap_or_else(|| "Codex request failed".to_string());
            emit_error(event_tx, &message);
        }
        "item/started" => {
            if let Some(kind) = params
                .get("item")
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
            {
                emit_status(event_tx, &format!("Codex · working · {kind}"));
            }
        }
        "account/login/completed" => {
            if params.get("success").and_then(Value::as_bool) == Some(true) {
                state.reconnect_after_login = true;
                emit_status(event_tx, "Codex · signed in; reconnecting to load models");
            } else {
                state.reconnect_after_login = false;
                emit_error(
                    event_tx,
                    params
                        .get("error")
                        .map(error_text)
                        .as_deref()
                        .unwrap_or("Codex sign-in failed"),
                );
            }
        }
        _ => {}
    }
}

fn restart_after_login(
    state: &mut WorkerState,
    event_tx: &WorkerEvents,
    command_tx: &SyncSender<Command>,
) {
    stop_process(state);
    state.ready = false;
    state.signed_in = false;
    state.thread_id = None;
    state.turn_id = None;
    state.pending_approval = None;
    state.pending.clear();
    state.login_requested = false;
    emit_status(event_tx, "Codex · reconnecting after sign in");
    let _ = start_process(state, event_tx, command_tx);
}

fn respond_to_approval(
    state: &mut WorkerState,
    accept: bool,
    event_tx: &WorkerEvents,
) {
    let Some(request_id) = state.pending_approval.take() else {
        return;
    };
    let decision = if accept { "accept" } else { "decline" };
    let response = json!({
        "id": request_id,
        "result": {"decision": decision},
    });
    if write_line(state, &format!("{response}\n")).is_err() {
        emit_error(event_tx, "Codex approval response could not be sent");
    } else {
        emit_status(
            event_tx,
            if accept {
                "Codex · approval accepted"
            } else {
                "Codex · approval declined"
            },
        );
    }
}

fn reject_request(state: &mut WorkerState, id: u64, message: &str) {
    let response = json!({
        "id": id,
        "error": {"code": -32601, "message": message},
    });
    let _ = write_line(state, &format!("{response}\n"));
}

fn try_start_pending_prompt(state: &mut WorkerState, event_tx: &WorkerEvents) {
    if !state.ready || !state.signed_in || state.turn_id.is_some() {
        return;
    }
    if state.thread_id.is_some() {
        start_turn(state, event_tx);
        return;
    }
    let Some(prompt) = state.pending_prompt.as_ref() else {
        return;
    };
    let workspace = prompt.workspace.clone();
    let sandbox = prompt.mode.sandbox();
    let mut params = json!({
        "cwd": workspace,
        "approvalPolicy": "on-request",
        "sandbox": sandbox,
    });
    if let Some(model) = state.model.as_deref() {
        params["model"] = Value::String(model.to_string());
    }
    let (method, request) = if let Some(id) = &state.conversation_id {
        params["threadId"] = json!(id);
        ("thread/resume", PendingRequest::ThreadResume)
    } else {
        ("thread/start", PendingRequest::ThreadStart)
    };
    if send_rpc(state, event_tx, method, params, request).is_err() {
        state.pending_prompt = None;
        event_tx.send(CodexWorkerEvent::Busy(false));
    }
}

fn request_login(state: &mut WorkerState, event_tx: &WorkerEvents) {
    if send_rpc(
        state,
        event_tx,
        "account/login/start",
        json!({"type": "chatgpt"}),
        PendingRequest::AccountLoginStart,
    )
    .is_err()
    {
        state.login_requested = false;
    } else {
        emit_status(event_tx, "Codex · opening sign in");
    }
}

fn start_turn(state: &mut WorkerState, event_tx: &WorkerEvents) {
    let Some(thread_id) = state.thread_id.clone() else {
        return;
    };
    let Some(prompt) = state.pending_prompt.as_ref() else {
        return;
    };
    if let Some(reasoning) = prompt.reasoning.as_deref()
        && !state.reasoning_options.is_empty()
        && !state
            .reasoning_options
            .iter()
            .any(|option| option == reasoning)
    {
        state.pending_prompt = None;
        event_tx.send(CodexWorkerEvent::Busy(false));
        emit_error(
            event_tx,
            "Selected reasoning effort is not supported by the selected model",
        );
        return;
    }
    let Some(prompt) = state.pending_prompt.take() else {
        return;
    };
    let attachments = prompt.attachments.clone();
    let attached_names = attachments.iter().map(|item| item.name.as_str()).collect::<Vec<_>>().join(" · ");
    let mut display_text = if prompt.text.is_empty() {
        "Please review the attached files.".to_string()
    } else {
        prompt.text.clone()
    };
    if !attachments.is_empty() {
        display_text.push_str(&format!("\n[Attached: {attached_names}]"));
    }
    start_transcript_turn(state, display_text, event_tx);
    event_tx.send(CodexWorkerEvent::Busy(true));
    emit_status(event_tx, "Codex · working");
    let input = build_turn_input(&prompt.text, &attachments);
    let mut params = json!({
        "threadId": thread_id,
        "input": input,
    });
    if let Some(model) = state.model.as_deref() {
        params["model"] = Value::String(model.to_string());
    }
    if let Some(reasoning) = prompt.reasoning {
        params["effort"] = Value::String(reasoning);
    }
    if send_rpc(
        state,
        event_tx,
        "turn/start",
        params,
        PendingRequest::TurnStart,
    )
    .is_err()
    {
        event_tx.send(CodexWorkerEvent::Busy(false));
    }
}

fn build_turn_input(text: &str, attachments: &[Attachment]) -> Vec<Value> {
    let mut input = Vec::with_capacity(usize::from(!text.is_empty()) + attachments.len());
    if !text.is_empty() {
        input.push(json!({"type": "text", "text": text}));
    } else if attachments.iter().all(|item| item.is_image()) {
        input.push(json!({"type": "text", "text": "Please review the attached image(s)."}));
    }
    for attachment in attachments {
        match &attachment.kind {
            AttachmentKind::Image(image) => input.push(json!({
                "type": "image",
                "url": image.data_url,
                "detail": "auto",
            })),
            AttachmentKind::Text(contents) => input.push(json!({
                "type": "text",
                "text": format!("[Begin attached file: {}]\n{}\n[End attached file]", attachment.name, contents),
            })),
        }
    }
    input
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct CodexChatMessage {
    pub user: bool,
    pub body: String,
}

fn start_transcript_turn(
    state: &mut WorkerState,
    body: String,
    event_tx: &WorkerEvents,
) {
    const MAX_TURNS: usize = 16;
    if state.transcript.len() >= MAX_TURNS * 2 {
        state.transcript.drain(..2);
    }
    state.transcript.push(CodexChatMessage { user: true, body });
    state.transcript.push(CodexChatMessage {
        user: false,
        body: String::new(),
    });
    emit_transcript(state, event_tx);
}

fn append_transcript(
    state: &mut WorkerState,
    value: &str,
    event_tx: &WorkerEvents,
) {
    if let Some(reply) = state.transcript.last_mut().filter(|entry| !entry.user) {
        reply.body.push_str(value);
        if reply.body.len() > MAX_TRANSCRIPT_CHARS
            && let Some((end, _)) = reply.body.char_indices().nth(MAX_TRANSCRIPT_CHARS)
        {
            reply.body.truncate(end);
        }
    } else {
        state.transcript.push(CodexChatMessage {
            user: false,
            body: bound_transcript(value),
        });
    }
    while state.transcript.len() > 2
        && state
            .transcript
            .iter()
            .map(|entry| entry.body.len())
            .sum::<usize>()
            > MAX_TRANSCRIPT_CHARS
    {
        state.transcript.drain(..2);
    }
    event_tx.stream_transcript(&state.transcript);
}

fn has_inflight_turn(state: &WorkerState) -> bool {
    state.turn_id.is_some()
        || state.pending.values().any(|request| {
            matches!(
                request,
                PendingRequest::ThreadStart
                    | PendingRequest::ThreadResume
                    | PendingRequest::TurnStart
            )
        })
}

fn reset_conversation(state: &mut WorkerState, event_tx: &WorkerEvents) {
    respond_to_approval(state, false, event_tx);
    state.thread_id = None;
    state.conversation_id = None;
    state.pending_prompt = None;
    state.transcript.clear();
    emit_transcript(state, event_tx);
}

fn emit_history(state: &WorkerState, event_tx: &WorkerEvents) {
    event_tx.send(CodexWorkerEvent::History {
        entries: state.history.summaries(),
        selected: state.conversation_id.clone(),
    });
}

fn emit_transcript(state: &WorkerState, event_tx: &WorkerEvents) {
    event_tx.send(CodexWorkerEvent::Transcript(state.transcript.clone()));
}

fn send_rpc(
    state: &mut WorkerState,
    event_tx: &WorkerEvents,
    method: &str,
    params: Value,
    kind: PendingRequest,
) -> Result<(), ()> {
    state.next_id = state.next_id.saturating_add(1);
    let id = state.next_id;
    let line = rpc_line(id, method, params);
    if write_line(state, &line).is_err() {
        emit_error(event_tx, &format!("Codex could not send {method}"));
        return Err(());
    }
    state.pending.insert(id, kind);
    Ok(())
}

fn write_line(state: &mut WorkerState, line: &str) -> io::Result<()> {
    let Some(stdin) = state.stdin.as_mut() else {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "Codex stdin unavailable",
        ));
    };
    stdin.write_all(line.as_bytes())?;
    stdin.flush()
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> io::Result<Option<String>> {
    read_bounded_line_with_limit(reader, MAX_PROTOCOL_LINE_BYTES)
}

fn read_bounded_line_with_limit<R: BufRead>(
    reader: &mut R,
    limit: usize,
) -> io::Result<Option<String>> {
    let mut bytes = Vec::with_capacity(1024);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            return String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8"));
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if bytes.len().saturating_add(take) > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Codex protocol line exceeded the 2 MiB limit",
            ));
        }
        bytes.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            return String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8"));
        }
    }
}

fn stop_process(state: &mut WorkerState) {
    state.stdin.take();
    if let Some(mut child) = state.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn emit_status(event_tx: &WorkerEvents, value: &str) {
    event_tx.send(CodexWorkerEvent::Status(value.to_string()));
}

fn model_id(model: &Value) -> Option<&str> {
    model
        .get("model")
        .or_else(|| model.get("id"))
        .and_then(Value::as_str)
}

fn reasoning_catalog(model: &Value) -> (Vec<String>, Option<String>) {
    let mut options = Vec::with_capacity(MAX_REASONING_OPTIONS);
    if let Some(values) = model
        .get("supportedReasoningEfforts")
        .and_then(Value::as_array)
    {
        for value in values {
            let Some(effort) = value.get("reasoningEffort").and_then(Value::as_str) else {
                continue;
            };
            let Some(effort) = bound_reasoning(effort) else {
                continue;
            };
            if !options.iter().any(|option| option == &effort) {
                options.push(effort);
            }
            if options.len() == MAX_REASONING_OPTIONS {
                break;
            }
        }
    }
    let default = model
        .get("defaultReasoningEffort")
        .and_then(Value::as_str)
        .and_then(bound_reasoning)
        .filter(|effort| options.iter().any(|option| option == effort));
    (options, default)
}

fn emit_error(event_tx: &WorkerEvents, value: &str) {
    event_tx.send(CodexWorkerEvent::Error(bound_error(value)));
}

#[cfg(test)]
mod tests {
    use super::{
        CodexWorkerEvent, Command, MAX_QUEUED_EVENTS, PendingRequest, Prompt, WorkerEvents,
        WorkerState, build_turn_input, handle_command, handle_line, handle_notification,
        handle_response,
    };
    use crate::ai_attachments::Attachment;
    use crate::codex_image::encode_rgba;
    use crate::codex::CodexMode;
    use serde_json::{Value, json};
    use std::{
        io::{BufReader, Cursor, ErrorKind},
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    #[test]
    fn worker_state_starts_disconnected_and_empty() {
        let state = WorkerState::default();
        assert!(!state.ready);
        assert!(!state.signed_in);
        assert!(state.thread_id.is_none());
        assert!(state.transcript.is_empty());
        assert!(state.reasoning_options.is_empty());
        assert!(state.reasoning_default.is_none());
    }

    #[test]
    fn stale_process_exit_is_ignored_after_generation_changes() {
        let event_tx = WorkerEvents::default();
        let (command_tx, _command_rx) = mpsc::sync_channel(8);
        let mut state = WorkerState {
            process_generation: 2,
            ready: true,
            signed_in: true,
            ..WorkerState::default()
        };

        handle_command(
            Command::ProcessExited(1),
            &mut state,
            &event_tx,
            &command_tx,
        );

        assert!(state.ready);
        assert!(state.signed_in);
        assert_eq!(state.process_generation, 2);
        assert!(event_tx.try_recv().is_none());
    }

    #[test]
    fn successful_login_schedules_a_catalog_refresh_reconnect() {
        let event_tx = WorkerEvents::default();
        let mut state = WorkerState::default();

        handle_notification(
            "account/login/completed",
            &json!({"success": true}),
            &mut state,
            &event_tx,
        );

        assert!(state.reconnect_after_login);
        assert!(matches!(
            event_tx.try_recv(),
            Some(CodexWorkerEvent::Status(message))
                if message.contains("reconnecting to load models")
        ));
    }

    #[test]
    fn protocol_reader_trims_line_endings_and_rejects_oversized_frames() {
        let mut reader = BufReader::new(Cursor::new(b"hello\r\nworld".to_vec()));
        assert_eq!(
            super::read_bounded_line_with_limit(&mut reader, 32).unwrap(),
            Some("hello".to_string())
        );
        assert_eq!(
            super::read_bounded_line_with_limit(&mut reader, 32).unwrap(),
            Some("world".to_string())
        );
        assert_eq!(
            super::read_bounded_line_with_limit(&mut reader, 32).unwrap(),
            None
        );

        let mut oversized = BufReader::new(Cursor::new(b"123456789\n".to_vec()));
        let error = super::read_bounded_line_with_limit(&mut oversized, 8).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn prompt_keeps_mode_and_workspace_explicit() {
        let prompt = Prompt {
            text: "hello".to_string(),
            mode: CodexMode::Task,
            workspace: PathBuf::from("C:\\work"),
            reasoning: Some("xhigh".to_string()),
            attachments: Vec::new(),
        };
        assert_eq!(prompt.mode.sandbox(), "workspace-write");
        assert_eq!(prompt.workspace, PathBuf::from("C:\\work"));
        assert_eq!(prompt.reasoning.as_deref(), Some("xhigh"));
    }

    #[test]
    fn codex_turn_input_keeps_text_and_context_payloads_separate() {
        let input = build_turn_input(
            "Explain this",
            &[
                Attachment::context_text(
                    "context: hardware",
                    "Source: hardware\nCaptured: now\n\nGPU: RTX 5090",
                ),
                Attachment::text("note.txt", "private note"),
            ],
        );
        assert_eq!(
            input,
            vec![
                json!({"type": "text", "text": "Explain this"}),
                json!({
                    "type": "text",
                    "text": "[Begin attached file: context: hardware]\nSource: hardware\nCaptured: now\n\nGPU: RTX 5090\n[End attached file]"
                }),
                json!({
                    "type": "text",
                    "text": "[Begin attached file: note.txt]\nprivate note\n[End attached file]"
                }),
            ]
        );
    }

    #[test]
    fn codex_attachment_only_image_turn_has_an_explicit_prompt() {
        let image = encode_rgba(1, 1, &[255, 0, 0, 255]).unwrap();
        let input = build_turn_input("", &[Attachment::image("red.png", image.clone())]);
        assert_eq!(
            input,
            vec![
                json!({"type": "text", "text": "Please review the attached image(s)."}),
                json!({"type": "image", "url": image.data_url, "detail": "auto"}),
            ]
        );
    }

    #[test]
    fn streamed_delta_updates_a_bounded_transcript_event() {
        let event_tx = WorkerEvents::default();
        let mut state = WorkerState::default();
        handle_line(
            json!({
                "method": "item/agentMessage/delta",
                "params": {"delta": "hello"}
            })
            .to_string(),
            &mut state,
            &event_tx,
        );
        assert_eq!(state.transcript.len(), 1);
        assert_eq!(state.transcript[0].body, "hello");
        assert!(matches!(
            event_tx.try_recv(),
            Some(CodexWorkerEvent::Transcript(value)) if value.first().is_some_and(|entry| !entry.user && entry.body == "hello")
        ));
        assert!(event_tx.try_recv().is_none());
    }

    #[test]
    fn transcript_flood_keeps_latest_reply_and_control_events_in_order() {
        for status in ["completed", "failed", "interrupted"] {
            let events = WorkerEvents::default();
            let mut state = WorkerState::default();
            handle_notification(
                "turn/started",
                &json!({"turn": {"id": "active"}}),
                &mut state,
                &events,
            );
            let delta = json!({"delta": "x"});
            let delta_count = MAX_QUEUED_EVENTS * 4;
            for _ in 0..delta_count {
                handle_notification("item/agentMessage/delta", &delta, &mut state, &events);
            }
            handle_line(
                json!({
                    "id": 42,
                    "method": "item/commandExecution/requestApproval",
                    "params": {"command": "fixture-safe-action"}
                })
                .to_string(),
                &mut state,
                &events,
            );
            assert_eq!(state.pending_approval, Some(42));
            for _ in 0..delta_count {
                handle_notification("item/agentMessage/delta", &delta, &mut state, &events);
            }
            handle_notification(
                "turn/completed",
                &json!({"turn": {"id": "active", "status": status}}),
                &mut state,
                &events,
            );
            assert!(state.pending_approval.is_none());

            let delivered = std::iter::from_fn(|| events.try_recv())
                .filter(|event| !matches!(event, CodexWorkerEvent::Status(_)))
                .collect::<Vec<_>>();
            assert!(matches!(
                delivered.as_slice(),
                [
                    CodexWorkerEvent::Busy(true),
                    CodexWorkerEvent::Transcript(before_approval),
                    CodexWorkerEvent::Approval { request_id: 42, detail },
                    CodexWorkerEvent::Transcript(final_reply),
                    CodexWorkerEvent::History { .. },
                    CodexWorkerEvent::Busy(false),
                    ..
                ] if before_approval[0].body == "x".repeat(delta_count)
                    && detail == "fixture-safe-action"
                    && final_reply[0].body == "x".repeat(delta_count * 2)
            ));
            match status {
                "completed" => assert!(matches!(&delivered[6..], [CodexWorkerEvent::TurnCompleted])),
                "failed" => assert!(matches!(&delivered[6..], [CodexWorkerEvent::Error(_)])),
                _ => assert_eq!(delivered.len(), 6),
            }
        }
    }

    #[test]
    fn event_notifier_coalesces_and_rearms_after_drain() {
        let events = WorkerEvents::default();
        let notifications = Arc::new(AtomicUsize::new(0));
        let notifications_for_notifier = Arc::clone(&notifications);
        events.set_notifier(move || {
            notifications_for_notifier.fetch_add(1, Ordering::Relaxed);
            true
        });

        events.send(CodexWorkerEvent::Status("one".into()));
        assert_eq!(notifications.load(Ordering::Relaxed), 1);
        assert!(events.try_recv().is_some());
        events.send(CodexWorkerEvent::Status("two".into()));
        assert_eq!(notifications.load(Ordering::Relaxed), 1);
        events.finish_wakeup();
        assert_eq!(notifications.load(Ordering::Relaxed), 2);
        assert!(events.try_recv().is_some());
        events.finish_wakeup();
        assert_eq!(notifications.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn notifier_enqueue_during_callback_is_drained_without_loss() {
        let events = Arc::new(WorkerEvents::default());
        let notifications = Arc::new(AtomicUsize::new(0));
        let events_for_notifier = Arc::clone(&events);
        let notifications_for_notifier = Arc::clone(&notifications);
        events.set_notifier(move || {
            if notifications_for_notifier.fetch_add(1, Ordering::Relaxed) == 0 {
                events_for_notifier.send(CodexWorkerEvent::Status("during-callback".into()));
            }
            true
        });

        events.send(CodexWorkerEvent::Status("initial".into()));
        assert!(matches!(events.try_recv(), Some(CodexWorkerEvent::Status(text)) if text == "initial"));
        assert!(matches!(events.try_recv(), Some(CodexWorkerEvent::Status(text)) if text == "during-callback"));
        events.finish_wakeup();
        assert_eq!(notifications.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn full_event_queue_unblocks_on_receive_or_close() {
        for close in [false, true] {
            let events = Arc::new(WorkerEvents::default());
            for _ in 0..MAX_QUEUED_EVENTS {
                events.send(CodexWorkerEvent::Busy(true));
            }
            let (done_tx, done_rx) = mpsc::channel();
            let producer_events = Arc::clone(&events);
            let producer = thread::spawn(move || {
                producer_events.send(CodexWorkerEvent::Busy(false));
                done_tx.send(()).unwrap();
            });

            if close {
                events.close();
            } else {
                assert!(matches!(events.try_recv(), Some(CodexWorkerEvent::Busy(true))));
            }
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            producer.join().unwrap();
            let last = std::iter::from_fn(|| events.try_recv()).last();
            assert!(matches!(last, Some(CodexWorkerEvent::Busy(value)) if value == close));
        }
    }

    #[test]
    fn approval_requests_are_exposed_without_auto_accepting() {
        let event_tx = WorkerEvents::default();
        let mut state = WorkerState::default();
        handle_line(
            json!({
                "id": 42,
                "method": "item/commandExecution/requestApproval",
                "params": {"command": "cargo test"}
            })
            .to_string(),
            &mut state,
            &event_tx,
        );
        assert_eq!(state.pending_approval, Some(42));
        assert!(matches!(
            event_tx.try_recv(),
            Some(CodexWorkerEvent::Approval { request_id: 42, detail }) if detail == "cargo test"
        ));
    }

    #[test]
    fn model_list_prefers_the_server_default() {
        let event_tx = WorkerEvents::default();
        let mut state = WorkerState::default();
        handle_response(
            PendingRequest::ModelList,
            json!({
                "data": [
                    {"model": "fallback"},
                    {"model": "preferred", "isDefault": true}
                ]
            }),
            &mut state,
            &event_tx,
        );
        assert_eq!(state.model.as_deref(), Some("preferred"));
        assert!(matches!(
            event_tx.try_recv(),
            Some(CodexWorkerEvent::Model(value)) if value == "preferred"
        ));
    }

    #[test]
    fn explicit_model_override_wins_over_server_default() {
        let event_tx = WorkerEvents::default();
        let mut state = WorkerState {
            model_override: Some("gpt-5.6-luna".to_string()),
            ..WorkerState::default()
        };
        handle_response(
            PendingRequest::ModelList,
            json!({
                "data": [
                    {"model": "server-default", "isDefault": true}
                ]
            }),
            &mut state,
            &event_tx,
        );
        assert_eq!(state.server_model.as_deref(), Some("server-default"));
        assert_eq!(state.model.as_deref(), Some("gpt-5.6-luna"));
        assert!(matches!(
            event_tx.try_recv(),
            Some(CodexWorkerEvent::Model(value)) if value == "gpt-5.6-luna"
        ));
    }

    #[test]
    fn only_successful_active_turns_emit_completion_events() {
        for (status, error, expected) in [
            (Some("completed"), Value::Null, 1),
            (Some("interrupted"), Value::Null, 0),
            (Some("failed"), Value::Null, 0),
            (Some("completed"), json!({"message": "Request failed"}), 0),
            (None, Value::Null, 0),
        ] {
            let events = WorkerEvents::default();
            let mut state = WorkerState {
                thread_id: Some("thread".into()),
                turn_id: Some("active-turn".into()),
                ..WorkerState::default()
            };
            let stale = json!({"threadId": "thread", "turn": {"id": "previous-turn", "status": "completed"}});
            handle_notification("turn/completed", &stale, &mut state, &events);
            assert_eq!(state.turn_id.as_deref(), Some("active-turn"));

            let body = json!({"threadId": "thread", "turn": {"id": "active-turn", "status": status, "error": error}});
            for _ in 0..2 {
                handle_notification("turn/completed", &body, &mut state, &events);
            }
            let completions = std::iter::from_fn(|| events.try_recv())
                .filter(|event| matches!(event, CodexWorkerEvent::TurnCompleted))
                .count();
            assert_eq!(completions, expected, "{body}");
        }
    }

    #[test]
    fn completed_codex_conversation_survives_reopen_and_keeps_its_thread() {
        let path = std::env::temp_dir().join(format!(
            "darkboard-codex-history-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let events = WorkerEvents::default();
        let (commands, _command_rx) = mpsc::sync_channel(8);
        let mut state = WorkerState {
            history: super::History::load(path.clone()).unwrap(),
            thread_id: Some("original-thread".into()),
            conversation_id: Some("original-thread".into()),
            model: Some("fixture-model".into()),
            ..WorkerState::default()
        };
        super::start_transcript_turn(&mut state, "Review this module".into(), &events);
        handle_notification(
            "item/agentMessage/delta",
            &json!({"threadId": "original-thread", "delta": "Reviewed"}),
            &mut state,
            &events,
        );
        handle_notification(
            "turn/completed",
            &json!({"threadId": "original-thread", "turn": {"status": "completed"}}),
            &mut state,
            &events,
        );

        let mut reopened = WorkerState {
            history: super::History::load(path.clone()).unwrap(),
            pending_prompt: Some(Prompt {
                text: "Waiting for sign-in".into(),
                mode: CodexMode::Ask,
                workspace: std::path::PathBuf::from("."),
                reasoning: None,
                attachments: Vec::new(),
            }),
            ..WorkerState::default()
        };
        handle_command(
            Command::SelectChat("original-thread".into()),
            &mut reopened,
            &events,
            &commands,
        );
        assert_eq!(reopened.conversation_id.as_deref(), Some("original-thread"));
        assert!(reopened.thread_id.is_none());
        assert!(reopened.pending_prompt.is_none());
        assert_eq!(reopened.transcript[1].body, "Reviewed");
        handle_notification(
            "item/agentMessage/delta",
            &json!({"threadId": "old-thread", "delta": "Do not append"}),
            &mut reopened,
            &events,
        );
        assert_eq!(reopened.transcript[1].body, "Reviewed");

        let selected_id = reopened.conversation_id.clone().unwrap();
        handle_command(Command::RemoveChat(selected_id), &mut reopened, &events, &commands);
        assert!(
            super::History::load(path.clone())
                .unwrap()
                .summaries()
                .is_empty()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reasoning_catalog_is_bounded_and_deduplicated() {
        let (options, default) = super::reasoning_catalog(&json!({
            "supportedReasoningEfforts": [
                {"reasoningEffort": "low"},
                {"reasoningEffort": "low"},
                {"reasoningEffort": "unsafe value"},
                {"reasoningEffort": "xhigh"}
            ],
            "defaultReasoningEffort": "xhigh"
        }));
        assert_eq!(options, vec!["low", "xhigh"]);
        assert_eq!(default.as_deref(), Some("xhigh"));
    }

    #[test]
    fn login_response_only_emits_bounded_https_urls() {
        let event_tx = WorkerEvents::default();
        let mut state = WorkerState {
            login_requested: true,
            ..WorkerState::default()
        };
        handle_response(
            PendingRequest::AccountLoginStart,
            json!({"authUrl": "https://example.test/login"}),
            &mut state,
            &event_tx,
        );
        assert!(!state.login_requested);
        assert!(matches!(
            event_tx.try_recv(),
            Some(CodexWorkerEvent::LoginUrl(url)) if url == "https://example.test/login"
        ));

        let second_tx = WorkerEvents::default();
        let mut state = WorkerState {
            login_requested: true,
            ..WorkerState::default()
        };
        handle_response(
            PendingRequest::AccountLoginStart,
            json!({"authUrl": "file:///unsafe"}),
            &mut state,
            &second_tx,
        );
        assert!(matches!(
            second_tx.try_recv(),
            Some(CodexWorkerEvent::Error(message))
                if message.contains("unsafe browser URL")
        ));
    }
}
