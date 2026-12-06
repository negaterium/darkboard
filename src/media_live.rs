//! Worker-owned Windows GSMTC media provider.
//!
//! WinRT session objects never cross the UI boundary. The worker performs a
//! bounded snapshot and action call, then sends only the platform-neutral
//! [`crate::media`] types back to Slint.

use crate::{
    audio::AudioSnapshot,
    media::{
        MediaArtwork, MediaCapabilities, MediaSelection, MediaSessionSnapshot, MediaSnapshot, PlaybackStatus,
        RepeatMode, format_media_time, select_session,
    },
};
use image::ImageReader;
use std::{
    io::{self, Cursor},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};
use windows::{
    Foundation::TypedEventHandler,
    Media::Control::{
        CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
        GlobalSystemMediaTransportControlsSessionManager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
        PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
    },
    Media::MediaPlaybackAutoRepeatMode,
    Storage::Streams::{DataReader, IInputStream, IRandomAccessStream},
    Win32::Media::Audio::Endpoints::IAudioEndpointVolume,
    Win32::Media::Audio::{
        EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
        MMDeviceEnumerator, eConsole, eRender,
    },
    Win32::System::Com::{CLSCTX_ALL, CoCreateInstance},
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    core::Interface,
};

const MAX_ARTWORK_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Default)]
struct ArtworkCache {
    key: String,
    bytes: Option<Arc<Vec<u8>>>,
    decoded: Option<Arc<MediaArtwork>>,
    revision: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaAction {
    Previous,
    PlayPause,
    Next,
    Shuffle,
    Repeat,
    VolumeDown,
    ToggleMute,
    VolumeUp,
}

impl MediaAction {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "previous" => Some(Self::Previous),
            "play-pause" => Some(Self::PlayPause),
            "next" => Some(Self::Next),
            "shuffle" => Some(Self::Shuffle),
            "repeat" => Some(Self::Repeat),
            "volume-down" => Some(Self::VolumeDown),
            "toggle-mute" => Some(Self::ToggleMute),
            "volume-up" => Some(Self::VolumeUp),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Previous => "previous track",
            Self::PlayPause => "play/pause",
            Self::Next => "next track",
            Self::Shuffle => "shuffle",
            Self::Repeat => "repeat",
            Self::VolumeDown => "volume down",
            Self::ToggleMute => "mute",
            Self::VolumeUp => "volume up",
        }
    }
}

#[derive(Debug)]
enum Command {
    Refresh,
    RefreshSession,
    RefreshAudio,
    EventWake,
    Action(MediaAction),
    Seek(f64),
    SetVolume(f32),
    SetSelection(MediaSelection),
    Shutdown,
}

const MEDIA_CHANGED: u8 = 1 << 0;
const SESSIONS_CHANGED: u8 = 1 << 1;
const ARTWORK_CHANGED: u8 = 1 << 2;
const AUDIO_CHANGED: u8 = 1 << 3;

#[derive(Clone)]
struct EventSignal {
    command_tx: SyncSender<Command>,
    pending: Arc<AtomicU8>,
}

impl EventSignal {
    fn new(command_tx: SyncSender<Command>) -> Self {
        Self {
            command_tx,
            pending: Arc::new(AtomicU8::new(0)),
        }
    }

    fn notify(&self, changes: u8) {
        if self.pending.fetch_or(changes, Ordering::AcqRel) == 0 {
            // A full queue already contains a command that will wake the worker.
            let _ = self.command_tx.try_send(Command::EventWake);
        }
    }

    fn take_pending(&self) -> u8 {
        self.pending.swap(0, Ordering::AcqRel)
    }
}

struct SessionEventSubscription {
    session: GlobalSystemMediaTransportControlsSession,
    timeline_token: Option<i64>,
    playback_token: Option<i64>,
    media_properties_token: Option<i64>,
    metadata_events_observed: Arc<AtomicBool>,
    _timeline_handler: TypedEventHandler<
        GlobalSystemMediaTransportControlsSession,
        TimelinePropertiesChangedEventArgs,
    >,
    _playback_handler:
        TypedEventHandler<GlobalSystemMediaTransportControlsSession, PlaybackInfoChangedEventArgs>,
    _media_properties_handler: TypedEventHandler<
        GlobalSystemMediaTransportControlsSession,
        MediaPropertiesChangedEventArgs,
    >,
}

impl SessionEventSubscription {
    fn bind(session: GlobalSystemMediaTransportControlsSession, signal: &EventSignal) -> Self {
        let timeline_handler = TypedEventHandler::new({
            let signal = signal.clone();
            move |_sender, _args| {
                signal.notify(MEDIA_CHANGED);
                Ok(())
            }
        });
        let playback_handler = TypedEventHandler::new({
            let signal = signal.clone();
            move |_sender, _args| {
                signal.notify(MEDIA_CHANGED);
                Ok(())
            }
        });
        let metadata_events_observed = Arc::new(AtomicBool::new(false));
        let media_properties_handler = TypedEventHandler::new({
            let signal = signal.clone();
            let metadata_events_observed = Arc::clone(&metadata_events_observed);
            move |_sender, _args| {
                metadata_events_observed.store(true, Ordering::Release);
                signal.notify(MEDIA_CHANGED | ARTWORK_CHANGED);
                Ok(())
            }
        });
        let timeline_token = session.TimelinePropertiesChanged(&timeline_handler).ok();
        let playback_token = session.PlaybackInfoChanged(&playback_handler).ok();
        let media_properties_token = session
            .MediaPropertiesChanged(&media_properties_handler)
            .ok();
        Self {
            session,
            timeline_token,
            playback_token,
            media_properties_token,
            metadata_events_observed,
            _timeline_handler: timeline_handler,
            _playback_handler: playback_handler,
            _media_properties_handler: media_properties_handler,
        }
    }

    fn has_event_coverage(&self) -> bool {
        self.timeline_token.is_some()
            && self.playback_token.is_some()
            && self.media_properties_token.is_some()
    }
}

impl Drop for SessionEventSubscription {
    fn drop(&mut self) {
        if let Some(token) = self.timeline_token {
            let _ = self.session.RemoveTimelinePropertiesChanged(token);
        }
        if let Some(token) = self.playback_token {
            let _ = self.session.RemovePlaybackInfoChanged(token);
        }
        if let Some(token) = self.media_properties_token {
            let _ = self.session.RemoveMediaPropertiesChanged(token);
        }
    }
}

struct MediaEventSubscriptions {
    manager: GlobalSystemMediaTransportControlsSessionManager,
    current_token: Option<i64>,
    sessions_token: Option<i64>,
    _current_handler: TypedEventHandler<
        GlobalSystemMediaTransportControlsSessionManager,
        CurrentSessionChangedEventArgs,
    >,
    _sessions_handler: TypedEventHandler<
        GlobalSystemMediaTransportControlsSessionManager,
        SessionsChangedEventArgs,
    >,
    sessions: Vec<SessionEventSubscription>,
    session_list_bound: bool,
}

#[windows::core::implement(IMMNotificationClient)]
struct AudioEndpointNotificationClient {
    signal: EventSignal,
}

impl AudioEndpointNotificationClient {
    #[allow(clippy::new_ret_no_self)]
    fn new(signal: EventSignal) -> IMMNotificationClient {
        Self { signal }.into()
    }
}

#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for AudioEndpointNotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        _device_id: &windows::core::PCWSTR,
        _new_state: windows::Win32::Media::Audio::DEVICE_STATE,
    ) -> windows::core::Result<()> {
        self.signal.notify(AUDIO_CHANGED);
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.signal.notify(AUDIO_CHANGED);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device_id: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.signal.notify(AUDIO_CHANGED);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _device_id: &windows::core::PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender {
            self.signal.notify(AUDIO_CHANGED);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _device_id: &windows::core::PCWSTR,
        _key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        self.signal.notify(AUDIO_CHANGED);
        Ok(())
    }
}

struct AudioEndpointWatcher {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl AudioEndpointWatcher {
    fn bind(signal: &EventSignal) -> Option<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()? };
        let client = AudioEndpointNotificationClient::new(signal.clone());
        unsafe {
            enumerator
                .RegisterEndpointNotificationCallback(&client)
                .ok()?;
        }
        Some(Self { enumerator, client })
    }
}

impl Drop for AudioEndpointWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

impl MediaEventSubscriptions {
    fn bind(
        manager: &GlobalSystemMediaTransportControlsSessionManager,
        signal: &EventSignal,
    ) -> Self {
        let current_handler = TypedEventHandler::new({
            let signal = signal.clone();
            move |_sender, _args| {
                signal.notify(MEDIA_CHANGED | SESSIONS_CHANGED);
                Ok(())
            }
        });
        let sessions_handler = TypedEventHandler::new({
            let signal = signal.clone();
            move |_sender, _args| {
                signal.notify(MEDIA_CHANGED | SESSIONS_CHANGED);
                Ok(())
            }
        });
        let current_token = manager.CurrentSessionChanged(&current_handler).ok();
        let sessions_token = manager.SessionsChanged(&sessions_handler).ok();
        let mut subscriptions = Self {
            manager: manager.clone(),
            current_token,
            sessions_token,
            _current_handler: current_handler,
            _sessions_handler: sessions_handler,
            sessions: Vec::new(),
            session_list_bound: false,
        };
        subscriptions.rebind_sessions(signal);
        subscriptions
    }

    fn rebind_sessions(&mut self, signal: &EventSignal) {
        self.session_list_bound = false;
        let Ok(sessions) = self.manager.GetSessions() else {
            return;
        };
        let Ok(size) = sessions.Size() else {
            return;
        };
        let mut previous = std::mem::take(&mut self.sessions);
        self.sessions.reserve(size as usize);
        for index in 0..size {
            let Ok(session) = sessions.GetAt(index) else {
                continue;
            };
            let existing = previous.iter().position(|subscription| {
                subscription.session == session && subscription.has_event_coverage()
            });
            let subscription = match existing {
                Some(index) => previous.swap_remove(index),
                None => SessionEventSubscription::bind(session, signal),
            };
            self.sessions.push(subscription);
        }
        self.session_list_bound = self.sessions.len() == size as usize;
    }

    fn has_event_coverage(&self) -> bool {
        self.current_token.is_some()
            && self.sessions_token.is_some()
            && self.session_list_bound
            && self
                .sessions
                .iter()
                .all(SessionEventSubscription::has_event_coverage)
    }

    fn can_slow_refresh(&self) -> bool {
        self.has_event_coverage()
            && self.sessions.iter().all(|subscription| {
                subscription
                    .metadata_events_observed
                    .load(Ordering::Acquire)
            })
    }
}

impl Drop for MediaEventSubscriptions {
    fn drop(&mut self) {
        if let Some(token) = self.current_token {
            let _ = self.manager.RemoveCurrentSessionChanged(token);
        }
        if let Some(token) = self.sessions_token {
            let _ = self.manager.RemoveSessionsChanged(token);
        }
    }
}

#[derive(Clone, Debug)]
pub enum MediaWorkerEvent {
    Snapshot(MediaSnapshot),
    Audio(AudioSnapshot),
    Error(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaRequestError {
    Busy,
    Closed,
}

pub struct MediaWorker {
    command_tx: SyncSender<Command>,
    event_rx: Receiver<MediaWorkerEvent>,
    needs_refresh_fallback: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MediaWorker {
    pub fn start() -> io::Result<Self> {
        let (command_tx, command_rx) = mpsc::sync_channel(4);
        let (event_tx, event_rx) = mpsc::sync_channel(8);
        let worker_command_tx = command_tx.clone();
        let needs_refresh_fallback = Arc::new(AtomicBool::new(true));
        let worker_needs_refresh_fallback = Arc::clone(&needs_refresh_fallback);
        let join = thread::Builder::new()
            .name("darkboard-media".to_string())
            .spawn(move || {
                let mut selection = MediaSelection::default();
                let mut artwork_cache = ArtworkCache::default();
                let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
                let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                    .ok()
                    .and_then(|operation| operation.join().ok());
                if manager.is_none() {
                    let _ = event_tx.try_send(MediaWorkerEvent::Error(
                        "Windows media session manager is unavailable".to_string(),
                    ));
                }
                let event_signal = EventSignal::new(worker_command_tx);
                let mut subscriptions = manager
                    .as_ref()
                    .map(|manager| MediaEventSubscriptions::bind(manager, &event_signal));
                worker_needs_refresh_fallback.store(
                    !subscriptions
                        .as_ref()
                        .is_some_and(MediaEventSubscriptions::can_slow_refresh),
                    Ordering::Release,
                );
                let audio_watcher = AudioEndpointWatcher::bind(&event_signal);
                while let Ok(command) = command_rx.recv() {
                    let pending = event_signal.take_pending();
                    let refresh_session =
                        matches!(command, Command::Refresh | Command::RefreshSession);
                    let refresh_audio = matches!(command, Command::Refresh | Command::RefreshAudio);
                    if pending & ARTWORK_CHANGED != 0 {
                        artwork_cache.key.clear();
                    }
                    if let Some(subscriptions) = subscriptions.as_mut()
                        && (pending & SESSIONS_CHANGED != 0
                            || refresh_session && !subscriptions.has_event_coverage())
                    {
                        subscriptions.rebind_sessions(&event_signal);
                    }
                    match command {
                        Command::Refresh
                        | Command::RefreshSession
                        | Command::RefreshAudio
                        | Command::EventWake => {}
                        Command::Action(action) => {
                            let event = manager.as_ref().map_or_else(
                                || MediaWorkerEvent::Error("media provider unavailable".into()),
                                |manager| match apply_action(manager, action, &selection) {
                                    Ok(()) => {
                                        match read_snapshot(manager, &selection, &mut artwork_cache)
                                        {
                                            Ok(snapshot) => MediaWorkerEvent::Snapshot(snapshot),
                                            Err(error) => MediaWorkerEvent::Error(error),
                                        }
                                    }
                                    Err(error) => MediaWorkerEvent::Error(error),
                                },
                            );
                            let _ = event_tx.try_send(event);
                            let audio =
                                read_audio_snapshot().unwrap_or_else(AudioSnapshot::unavailable);
                            let _ = event_tx.try_send(MediaWorkerEvent::Audio(audio));
                        }
                        Command::Seek(position_secs) => {
                            let event = manager.as_ref().map_or_else(
                                || MediaWorkerEvent::Error("media provider unavailable".into()),
                                |manager| match apply_seek(manager, &selection, position_secs) {
                                    Ok(()) => {
                                        match read_snapshot(manager, &selection, &mut artwork_cache)
                                        {
                                            Ok(snapshot) => MediaWorkerEvent::Snapshot(snapshot),
                                            Err(error) => MediaWorkerEvent::Error(error),
                                        }
                                    }
                                    Err(error) => MediaWorkerEvent::Error(error),
                                },
                            );
                            let _ = event_tx.try_send(event);
                        }
                        Command::SetVolume(percent) => {
                            let event = match apply_audio_volume(percent) {
                                Ok(()) => MediaWorkerEvent::Audio(
                                    read_audio_snapshot()
                                        .unwrap_or_else(AudioSnapshot::unavailable),
                                ),
                                Err(error) => MediaWorkerEvent::Error(error),
                            };
                            let _ = event_tx.try_send(event);
                        }
                        Command::SetSelection(next) => {
                            selection = next;
                            let event = manager.as_ref().map_or_else(
                                || MediaWorkerEvent::Error("media provider unavailable".into()),
                                |manager| match read_snapshot(
                                    manager,
                                    &selection,
                                    &mut artwork_cache,
                                ) {
                                    Ok(snapshot) => MediaWorkerEvent::Snapshot(snapshot),
                                    Err(error) => MediaWorkerEvent::Error(error),
                                },
                            );
                            let _ = event_tx.try_send(event);
                        }
                        Command::Shutdown => break,
                    }
                    if refresh_session || pending & MEDIA_CHANGED != 0 {
                        worker_needs_refresh_fallback.store(
                            !subscriptions
                                .as_ref()
                                .is_some_and(MediaEventSubscriptions::can_slow_refresh),
                            Ordering::Release,
                        );
                        emit_session_refresh(
                            manager.as_ref(),
                            &selection,
                            &mut artwork_cache,
                            &event_tx,
                        );
                    }
                    if refresh_audio || pending & AUDIO_CHANGED != 0 {
                        let audio =
                            read_audio_snapshot().unwrap_or_else(AudioSnapshot::unavailable);
                        let _ = event_tx.try_send(MediaWorkerEvent::Audio(audio));
                    }
                }
                drop(subscriptions);
                drop(audio_watcher);
                drop(event_signal);
                if initialized {
                    unsafe { RoUninitialize() };
                }
            })?;
        Ok(Self {
            command_tx,
            event_rx,
            needs_refresh_fallback,
            join: Some(join),
        })
    }

    pub fn request_refresh(&self) -> Result<(), MediaRequestError> {
        self.request(Command::Refresh)
    }

    pub fn request_session_refresh(&self) -> Result<(), MediaRequestError> {
        self.request(Command::RefreshSession)
    }

    pub fn request_audio_refresh(&self) -> Result<(), MediaRequestError> {
        self.request(Command::RefreshAudio)
    }

    /// Reports incomplete native event subscriptions or sessions that have yet to
    /// publish a metadata notification.
    pub fn needs_refresh_fallback(&self) -> bool {
        self.needs_refresh_fallback.load(Ordering::Acquire)
    }

    pub fn request_action(&self, action: MediaAction) -> Result<(), MediaRequestError> {
        self.request(Command::Action(action))
    }

    pub fn request_seek(&self, position_secs: f64) -> Result<(), MediaRequestError> {
        self.request(Command::Seek(position_secs))
    }

    pub fn request_volume(&self, percent: f32) -> Result<(), MediaRequestError> {
        self.request(Command::SetVolume(percent))
    }

    pub fn set_selection(&self, selection: MediaSelection) -> Result<(), MediaRequestError> {
        self.request(Command::SetSelection(selection))
    }

    fn request(&self, command: Command) -> Result<(), MediaRequestError> {
        match self.command_tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(MediaRequestError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(MediaRequestError::Closed),
        }
    }

    pub fn try_recv(&self) -> Option<MediaWorkerEvent> {
        self.event_rx.try_recv().ok()
    }
}

impl Drop for MediaWorker {
    fn drop(&mut self) {
        let _ = self.command_tx.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn emit_session_refresh(
    manager: Option<&GlobalSystemMediaTransportControlsSessionManager>,
    selection: &MediaSelection,
    artwork_cache: &mut ArtworkCache,
    event_tx: &SyncSender<MediaWorkerEvent>,
) {
    let event = manager.map_or_else(
        || MediaWorkerEvent::Error("media provider unavailable".into()),
        |manager| match read_snapshot(manager, selection, artwork_cache) {
            Ok(snapshot) => MediaWorkerEvent::Snapshot(snapshot),
            Err(error) => MediaWorkerEvent::Error(error),
        },
    );
    let _ = event_tx.try_send(event);
}

fn read_snapshot(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    selection: &MediaSelection,
    artwork_cache: &mut ArtworkCache,
) -> Result<MediaSnapshot, String> {
    let current = manager.GetCurrentSession().ok();
    let sessions = manager
        .GetSessions()
        .map_err(|error| format!("GetSessions failed: {error}"))?;
    let size = sessions
        .Size()
        .map_err(|error| format!("session list size failed: {error}"))?;
    let mut snapshots = Vec::with_capacity(size as usize);
    let mut native_sessions = Vec::with_capacity(size as usize);
    for index in 0..size {
        let session = sessions
            .GetAt(index)
            .map_err(|error| format!("session {index} failed: {error}"))?;
        snapshots.push(read_session(
            &session,
            index,
            current.as_ref().is_some_and(|value| value == &session),
        ));
        native_sessions.push(session);
    }
    let selected = select_session(&snapshots, selection, None);
    match selected {
        Some(index) => {
            let mut snapshot = snapshots.swap_remove(index);
            let session = native_sessions.swap_remove(index);
            let key = artwork_key(&snapshot);
            if artwork_cache.key != key {
                artwork_cache.key = key;
                artwork_cache.bytes = read_artwork_bytes(&session).map(Arc::new);
                artwork_cache.decoded = artwork_cache
                    .bytes
                    .as_deref()
                    .and_then(|bytes| decode_artwork(bytes))
                    .map(Arc::new);
                artwork_cache.revision = artwork_cache.revision.wrapping_add(1).max(1);
            }
            snapshot.artwork_bytes = artwork_cache.bytes.clone();
            snapshot.artwork_rgba = artwork_cache.decoded.clone();
            snapshot.artwork_revision = artwork_cache.revision;
            Ok(MediaSnapshot::from_session(snapshot))
        }
        None => {
            artwork_cache.key.clear();
            artwork_cache.bytes = None;
            artwork_cache.decoded = None;
            artwork_cache.revision = artwork_cache.revision.wrapping_add(1).max(1);
            Ok(MediaSnapshot::no_session())
        }
    }
}

fn read_session(
    session: &GlobalSystemMediaTransportControlsSession,
    index: u32,
    is_current: bool,
) -> MediaSessionSnapshot {
    let app_id = session
        .SourceAppUserModelId()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    let playback_info = session.GetPlaybackInfo().ok();
    let status = playback_info
        .as_ref()
        .and_then(|info| info.PlaybackStatus().ok())
        .map(playback_status)
        .unwrap_or(PlaybackStatus::Unknown);
    let capabilities = playback_info
        .as_ref()
        .and_then(|info| info.Controls().ok())
        .map(|controls| MediaCapabilities {
            can_play: controls.IsPlayEnabled().unwrap_or(false),
            can_pause: controls.IsPauseEnabled().unwrap_or(false),
            can_toggle_play_pause: controls.IsPlayPauseToggleEnabled().unwrap_or(false),
            can_previous: controls.IsPreviousEnabled().unwrap_or(false),
            can_next: controls.IsNextEnabled().unwrap_or(false),
            can_shuffle: controls.IsShuffleEnabled().unwrap_or(false),
            can_repeat: controls.IsRepeatEnabled().unwrap_or(false),
            can_seek: controls.IsPlaybackPositionEnabled().unwrap_or(false),
        })
        .unwrap_or_default();
    let shuffle_enabled = playback_info
        .as_ref()
        .and_then(|info| info.IsShuffleActive().ok())
        .and_then(|value| value.Value().ok())
        .unwrap_or(false);
    let repeat_mode = playback_info
        .as_ref()
        .and_then(|info| info.AutoRepeatMode().ok())
        .and_then(|value| value.Value().ok())
        .map(repeat_mode)
        .unwrap_or_default();
    let playback_rate = playback_info
        .as_ref()
        .and_then(|info| info.PlaybackRate().ok())
        .and_then(|value| value.Value().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(1.0);

    let (position_secs, duration_secs) = session
        .GetTimelineProperties()
        .ok()
        .map(|timeline| {
            let start = timeline
                .StartTime()
                .map(|value| value.Duration)
                .unwrap_or(0);
            let end = timeline.EndTime().map(|value| value.Duration).unwrap_or(0);
            let min_seek = timeline
                .MinSeekTime()
                .map(|value| value.Duration)
                .unwrap_or(start);
            let max_seek = timeline
                .MaxSeekTime()
                .map(|value| value.Duration)
                .unwrap_or(end);
            let (range_start, range_end) = if end > start {
                (start, Some(end))
            } else if max_seek > min_seek {
                (min_seek, Some(max_seek))
            } else {
                (start, None)
            };
            let position = timeline.Position().map(|value| value.Duration).unwrap_or(0);
            let last_updated = timeline
                .LastUpdatedTime()
                .map(|value| value.UniversalTime)
                .unwrap_or(0);
            estimated_timeline_position(
                position,
                range_start,
                range_end,
                last_updated,
                status,
                playback_rate,
            )
        })
        .unwrap_or((0.0, None));
    let properties = session
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|operation| operation.join().ok());
    let title = properties
        .as_ref()
        .and_then(|value| value.Title().ok())
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    let artist = properties
        .as_ref()
        .and_then(|value| value.Artist().ok())
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    let album = properties
        .as_ref()
        .and_then(|value| value.AlbumTitle().ok())
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();

    MediaSessionSnapshot {
        session_id: format!("{app_id}#{index}"),
        app_id: app_id.clone(),
        source: app_id,
        title,
        artist,
        album,
        status,
        position_secs,
        duration_secs,
        playback_rate,
        capabilities,
        shuffle_enabled,
        repeat_mode,
        is_current,
        artwork_bytes: None,
        artwork_rgba: None,
        artwork_revision: 0,
        playback_kind: playback_info.as_ref().and_then(|info| info.PlaybackType().ok()).and_then(|value| value.Value().ok()).map(|value| value.0.clamp(0, 3) as u8).unwrap_or(0),
    }
}

const WINDOWS_EPOCH_OFFSET_TICKS: i64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: f64 = 10_000_000.0;
const MAX_TIMELINE_ESTIMATE_AGE_SECS: f64 = 24.0 * 60.0 * 60.0;

fn estimated_timeline_position(
    position_ticks: i64,
    range_start_ticks: i64,
    range_end_ticks: Option<i64>,
    last_updated_ticks: i64,
    status: PlaybackStatus,
    playback_rate: f64,
) -> (f64, Option<f64>) {
    let duration_secs = range_end_ticks
        .and_then(|end| end.checked_sub(range_start_ticks))
        .filter(|duration| *duration > 0)
        .map(time_span_seconds);
    let reported_position_ticks = position_ticks.saturating_sub(range_start_ticks).max(0);
    let mut position_secs = time_span_seconds(reported_position_ticks);

    if status.is_playing()
        && playback_rate.is_finite()
        && playback_rate > 0.0
        && last_updated_ticks > WINDOWS_EPOCH_OFFSET_TICKS
    {
        let now_ticks = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_nanos() / 100).ok())
            .and_then(|ticks| ticks.checked_add(WINDOWS_EPOCH_OFFSET_TICKS));
        if let Some(now_ticks) = now_ticks {
            let age_ticks = i128::from(now_ticks) - i128::from(last_updated_ticks);
            let age_secs = (age_ticks.max(0) as f64 / TICKS_PER_SECOND)
                .min(MAX_TIMELINE_ESTIMATE_AGE_SECS);
            position_secs += age_secs * playback_rate;
        }
    }

    if let Some(duration) = duration_secs {
        position_secs = position_secs.min(duration);
    }
    (position_secs, duration_secs)
}

fn artwork_key(snapshot: &MediaSessionSnapshot) -> String {
    format!(
        "{}\u{0}{}\u{0}{}\u{0}{}",
        snapshot.session_id, snapshot.title, snapshot.artist, snapshot.album
    )
}

const MAX_ARTWORK_SOURCE_EDGE: u32 = 4_096;
const MAX_ARTWORK_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_ARTWORK_DISPLAY_EDGE: u32 = 512;

fn decode_artwork(bytes: &[u8]) -> Option<MediaArtwork> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    if width == 0
        || height == 0
        || width > MAX_ARTWORK_SOURCE_EDGE
        || height > MAX_ARTWORK_SOURCE_EDGE
        || u64::from(width).saturating_mul(u64::from(height)) > MAX_ARTWORK_SOURCE_PIXELS
    {
        return None;
    }
    let image = image::load_from_memory(bytes).ok()?.thumbnail(
        MAX_ARTWORK_DISPLAY_EDGE,
        MAX_ARTWORK_DISPLAY_EDGE,
    );
    let rgba = image.to_rgba8();
    Some(MediaArtwork {
        width: rgba.width(),
        height: rgba.height(),
        rgba8: Arc::new(rgba.into_raw()),
    })
}

fn read_artwork_bytes(session: &GlobalSystemMediaTransportControlsSession) -> Option<Vec<u8>> {
    let properties = session
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|operation| operation.join().ok())?;
    let reference = properties.Thumbnail().ok()?;
    let stream = reference.OpenReadAsync().ok()?.join().ok()?;
    let random_access = stream.cast::<IRandomAccessStream>().ok()?;
    let size = random_access.Size().ok()?;
    if size == 0 || size > MAX_ARTWORK_BYTES {
        return None;
    }
    let input_stream = stream.cast::<IInputStream>().ok()?;
    let reader = DataReader::CreateDataReader(&input_stream).ok()?;
    let loaded = reader.LoadAsync(size as u32).ok()?.join().ok()?;
    if loaded != size as u32 {
        let _ = reader.Close();
        return None;
    }
    let mut bytes = vec![0_u8; size as usize];
    let result = reader.ReadBytes(&mut bytes);
    let _ = reader.Close();
    result.ok().map(|()| bytes)
}

fn selected_native_session(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    selection: &MediaSelection,
) -> Result<GlobalSystemMediaTransportControlsSession, String> {
    let current = manager.GetCurrentSession().ok();
    let sessions = manager
        .GetSessions()
        .map_err(|error| format!("GetSessions failed: {error}"))?;
    let size = sessions
        .Size()
        .map_err(|error| format!("session list size failed: {error}"))?;
    let mut native_sessions = Vec::with_capacity(size as usize);
    let mut snapshots = Vec::with_capacity(size as usize);
    for index in 0..size {
        let session = sessions
            .GetAt(index)
            .map_err(|error| format!("session {index} failed: {error}"))?;
        snapshots.push(read_session(
            &session,
            index,
            current.as_ref().is_some_and(|value| value == &session),
        ));
        native_sessions.push(session);
    }
    let index = select_session(&snapshots, selection, None)
        .ok_or_else(|| "no usable media session".to_string())?;
    native_sessions
        .into_iter()
        .nth(index)
        .ok_or_else(|| "selected media session disappeared".to_string())
}

fn apply_action(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    action: MediaAction,
    selection: &MediaSelection,
) -> Result<(), String> {
    if matches!(
        action,
        MediaAction::VolumeDown | MediaAction::ToggleMute | MediaAction::VolumeUp
    ) {
        return apply_audio_action(action);
    }
    let session = selected_native_session(manager, selection)?;
    let operation = match action {
        MediaAction::Previous => session
            .TrySkipPreviousAsync()
            .map_err(|error| format!("previous failed: {error}"))?,
        MediaAction::PlayPause => session
            .TryTogglePlayPauseAsync()
            .map_err(|error| format!("play/pause failed: {error}"))?,
        MediaAction::Next => session
            .TrySkipNextAsync()
            .map_err(|error| format!("next failed: {error}"))?,
        MediaAction::Shuffle => {
            let info = session
                .GetPlaybackInfo()
                .map_err(|error| format!("playback info failed: {error}"))?;
            let current = info
                .IsShuffleActive()
                .ok()
                .and_then(|value| value.Value().ok())
                .unwrap_or(false);
            session
                .TryChangeShuffleActiveAsync(!current)
                .map_err(|error| format!("shuffle failed: {error}"))?
        }
        MediaAction::Repeat => {
            let info = session
                .GetPlaybackInfo()
                .map_err(|error| format!("playback info failed: {error}"))?;
            let current = info
                .AutoRepeatMode()
                .ok()
                .and_then(|value| value.Value().ok())
                .map(repeat_mode)
                .unwrap_or_default();
            session
                .TryChangeAutoRepeatModeAsync(native_repeat_mode(current.next()))
                .map_err(|error| format!("repeat failed: {error}"))?
        }
        MediaAction::VolumeDown | MediaAction::ToggleMute | MediaAction::VolumeUp => {
            return apply_audio_action(action);
        }
    };
    let completed = operation
        .join()
        .map_err(|error| format!("media action failed: {error}"))?;
    if completed {
        Ok(())
    } else {
        Err("media session rejected the action".to_string())
    }
}

fn apply_seek(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    selection: &MediaSelection,
    position_secs: f64,
) -> Result<(), String> {
    if !position_secs.is_finite() || position_secs < 0.0 {
        return Err("invalid seek position".to_string());
    }
    let session = selected_native_session(manager, selection)?;
    let timeline = session
        .GetTimelineProperties()
        .map_err(|error| format!("timeline read failed: {error}"))?;
    let start = timeline
        .StartTime()
        .map(|value| value.Duration)
        .unwrap_or(0);
    let end = timeline.EndTime().map(|value| value.Duration).unwrap_or(0);
    let min_seek = timeline
        .MinSeekTime()
        .map(|value| value.Duration)
        .unwrap_or(start);
    let max_seek = timeline
        .MaxSeekTime()
        .map(|value| value.Duration)
        .unwrap_or(end);
    let range_start = if end > start {
        start
    } else if max_seek > min_seek {
        min_seek
    } else {
        start
    };
    let requested_position = range_start
        .checked_add(time_span_ticks(position_secs)?)
        .ok_or_else(|| "seek position is too large".to_string())?;
    let completed = session
        .TryChangePlaybackPositionAsync(requested_position)
        .map_err(|error| format!("seek failed: {error}"))?
        .join()
        .map_err(|error| format!("seek failed: {error}"))?;
    if completed {
        Ok(())
    } else {
        Err("media session rejected the seek".to_string())
    }
}

fn read_audio_snapshot() -> Result<AudioSnapshot, String> {
    let endpoint = default_audio_endpoint()?;
    let volume = unsafe {
        endpoint
            .GetMasterVolumeLevelScalar()
            .map_err(|error| format!("volume read failed: {error}"))?
    };
    let muted = unsafe {
        endpoint
            .GetMute()
            .map_err(|error| format!("mute read failed: {error}"))?
            != false
    };
    Ok(AudioSnapshot::ready(volume, muted))
}

fn apply_audio_volume(percent: f32) -> Result<(), String> {
    if !percent.is_finite() {
        return Err("invalid audio volume".to_string());
    }
    let scalar = percent.clamp(0.0, 100.0) / 100.0;
    let endpoint = default_audio_endpoint()?;
    unsafe { endpoint.SetMasterVolumeLevelScalar(scalar, core::ptr::null()) }
        .map_err(|error| format!("volume change failed: {error}"))
}

fn default_audio_endpoint() -> Result<IAudioEndpointVolume, String> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|error| format!("audio enumerator unavailable: {error}"))?
    };
    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|error| format!("default output unavailable: {error}"))?
    };
    unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .map_err(|error| format!("audio endpoint unavailable: {error}"))
    }
}

fn apply_audio_action(action: MediaAction) -> Result<(), String> {
    let endpoint = default_audio_endpoint()?;
    let null_context = core::ptr::null();
    unsafe {
        match action {
            MediaAction::VolumeDown => endpoint
                .VolumeStepDown(null_context)
                .map_err(|error| format!("volume down failed: {error}")),
            MediaAction::VolumeUp => endpoint
                .VolumeStepUp(null_context)
                .map_err(|error| format!("volume up failed: {error}")),
            MediaAction::ToggleMute => {
                let muted = endpoint
                    .GetMute()
                    .map_err(|error| format!("mute read failed: {error}"))?
                    != false;
                endpoint
                    .SetMute(!muted, null_context)
                    .map_err(|error| format!("mute change failed: {error}"))
            }
            _ => Ok(()),
        }
    }
}

fn playback_status(
    status: GlobalSystemMediaTransportControlsSessionPlaybackStatus,
) -> PlaybackStatus {
    match status {
        value if value == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Closed => {
            PlaybackStatus::Closed
        }
        value if value == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Stopped => {
            PlaybackStatus::Stopped
        }
        value if value == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing => {
            PlaybackStatus::Playing
        }
        value if value == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused => {
            PlaybackStatus::Paused
        }
        value if value == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Changing => {
            PlaybackStatus::Changing
        }
        _ => PlaybackStatus::Unknown,
    }
}

fn repeat_mode(mode: MediaPlaybackAutoRepeatMode) -> RepeatMode {
    match mode {
        value if value == MediaPlaybackAutoRepeatMode::Track => RepeatMode::Track,
        value if value == MediaPlaybackAutoRepeatMode::List => RepeatMode::List,
        _ => RepeatMode::None,
    }
}

fn native_repeat_mode(mode: RepeatMode) -> MediaPlaybackAutoRepeatMode {
    match mode {
        RepeatMode::None => MediaPlaybackAutoRepeatMode::None,
        RepeatMode::Track => MediaPlaybackAutoRepeatMode::Track,
        RepeatMode::List => MediaPlaybackAutoRepeatMode::List,
    }
}

fn time_span_seconds(value: i64) -> f64 {
    (value.max(0) as f64) / 10_000_000.0
}

fn time_span_ticks(seconds: f64) -> Result<i64, String> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("invalid seek position".to_string());
    }
    let ticks = seconds * 10_000_000.0;
    if ticks > i64::MAX as f64 {
        return Err("seek position is too large".to_string());
    }
    Ok(ticks.round() as i64)
}

#[allow(dead_code)]
fn _position_debug(seconds: f64) -> String {
    format_media_time(seconds)
}

#[cfg(test)]
mod tests {
    use super::{
        ARTWORK_CHANGED, AUDIO_CHANGED, Command, EventSignal, MEDIA_CHANGED, decode_artwork,
        time_span_ticks,
    };
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
    use std::{
        io::Cursor,
        sync::mpsc,
    };

    #[test]
    fn native_changes_survive_a_full_command_queue() {
        let (command_tx, command_rx) = mpsc::sync_channel(1);
        command_tx.try_send(Command::RefreshSession).unwrap();
        let signal = EventSignal::new(command_tx);

        signal.notify(MEDIA_CHANGED | ARTWORK_CHANGED);
        signal.notify(AUDIO_CHANGED);

        assert!(matches!(command_rx.try_recv(), Ok(Command::RefreshSession)));
        assert_eq!(
            signal.take_pending(),
            MEDIA_CHANGED | ARTWORK_CHANGED | AUDIO_CHANGED
        );
        assert_eq!(signal.take_pending(), 0);

        signal.notify(MEDIA_CHANGED);
        assert!(matches!(command_rx.try_recv(), Ok(Command::EventWake)));
        assert_eq!(signal.take_pending(), MEDIA_CHANGED);
    }

    #[test]
    fn artwork_decode_is_bounded_and_produces_rgba_pixels() {
        let source = ImageBuffer::from_pixel(1024, 768, Rgba([12, 34, 56, 255]));
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(source)
            .write_to(&mut encoded, ImageFormat::Png)
            .unwrap();
        let artwork = decode_artwork(encoded.get_ref()).expect("fixture artwork should decode");
        assert!(artwork.width <= 512);
        assert!(artwork.height <= 512);
        assert_eq!(artwork.rgba8.len(), artwork.width as usize * artwork.height as usize * 4);
    }

    #[test]
    fn oversized_artwork_source_is_rejected_before_decode() {
        let source = ImageBuffer::from_pixel(4097, 1, Rgba([12, 34, 56, 255]));
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(source)
            .write_to(&mut encoded, ImageFormat::Png)
            .unwrap();
        assert!(decode_artwork(encoded.get_ref()).is_none());
    }

    #[test]
    fn seek_positions_use_windows_100ns_units() {
        assert_eq!(time_span_ticks(1.25), Ok(12_500_000));
        assert_eq!(time_span_ticks(0.0000001), Ok(1));
    }

    #[test]
    fn invalid_or_overflowing_seek_positions_are_rejected() {
        assert!(time_span_ticks(-1.0).is_err());
        assert!(time_span_ticks(f64::NAN).is_err());
        assert!(time_span_ticks(f64::INFINITY).is_err());
        assert!(time_span_ticks(i64::MAX as f64 / 10_000_000.0 + 1.0).is_err());
    }
}
