//! Event-driven shared-mode rendering. Only the playback owner calls WASAPI.

use super::pcm::{EXTENSION_BYTES, Format, HEADER_BYTES, Resampler};
use super::{Event, RenderError, SpeechClip, wait};
use std::mem::{MaybeUninit, size_of};
use std::ptr::NonNull;
use std::slice;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::PCWSTR;

const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
const DRAIN_ALLOWANCE: Duration = Duration::from_secs(2);

pub(super) fn play(
    clip: &SpeechClip,
    cancel: &Event,
    reading: impl FnOnce(),
) -> Result<(), RenderError> {
    let invalidated = Arc::new(Event::new(true)?);
    let signals = Signals {
        cancel,
        invalidated: &invalidated,
    };
    let open_deadline = Instant::now() + OPEN_TIMEOUT;
    let check_open = || signals.check(open_deadline);
    check_open()?;
    let _apartment = Apartment::init()?;
    check_open()?;
    let stream = Stream::open(&invalidated, check_open)?;
    let mut resampler = Resampler::new(clip, &stream.format);
    check_open()?;
    let prime = resampler.next_batch(stream.frames);
    stream.queue(prime, &mut resampler)?;
    stream.endpoint.verify()?;
    check_open()?;
    let started = Instant::now();
    let running = stream.start()?;
    check_open()?;
    let deadline = started + resampler.duration() + DRAIN_ALLOWANCE;
    reading();
    let result = pump(
        stream.frames,
        &mut resampler,
        || signals.ready(&stream.ready, deadline),
        || native(unsafe { stream.client.GetCurrentPadding() }),
        |frames, resampler| stream.queue(frames, resampler),
    );
    // Error, timeout and Stop all discard any queued frames. Close happens on
    // the owner, while both the stream event and the COM apartment are alive.
    let stopped = running.stop_and_reset();
    let closed = stream.close();
    signals.check_interruption()?;
    result.and(stopped).and(closed)
}

fn pump(
    capacity: u32,
    resampler: &mut Resampler<'_>,
    mut ready: impl FnMut() -> Result<(), RenderError>,
    mut padding: impl FnMut() -> Result<u32, RenderError>,
    mut queue: impl FnMut(u32, &mut Resampler<'_>) -> Result<(), RenderError>,
) -> Result<(), RenderError> {
    loop {
        ready()?;
        let padded = padding()?;
        let available = capacity.checked_sub(padded).ok_or(RenderError::Native)?;
        let frames = resampler.next_batch(available);
        if frames > 0 {
            queue(frames, resampler)?;
        } else if padded == 0 {
            return Ok(());
        }
    }
}

struct Signals<'a> {
    cancel: &'a Event,
    invalidated: &'a Event,
}

impl Signals<'_> {
    fn check_interruption(&self) -> Result<(), RenderError> {
        match wait(&[self.cancel.raw(), self.invalidated.raw()], Duration::ZERO)? {
            Some(0) => Err(RenderError::Cancelled),
            Some(_) => Err(RenderError::DeviceChanged),
            None => Ok(()),
        }
    }

    fn check(&self, deadline: Instant) -> Result<(), RenderError> {
        self.check_interruption()?;
        if Instant::now() >= deadline {
            return Err(RenderError::Deadline);
        }
        Ok(())
    }

    fn ready(&self, ready: &Event, deadline: Instant) -> Result<(), RenderError> {
        wait(
            &[self.cancel.raw(), self.invalidated.raw(), ready.raw()],
            deadline.saturating_duration_since(Instant::now()),
        )?;
        self.check(deadline)
    }
}

struct Apartment;

impl Apartment {
    fn init() -> Result<Self, RenderError> {
        native(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() })?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // Balances each successful initialization, including S_FALSE.
        unsafe { CoUninitialize() };
    }
}

struct Stream {
    // Release the two WASAPI interfaces before dropping the stream event.
    render: IAudioRenderClient,
    client: IAudioClient,
    ready: Event,
    endpoint: EndpointWatch,
    format: Format,
    frames: u32,
}

impl Stream {
    fn open(
        invalidated: &Arc<Event>,
        check_open: impl Fn() -> Result<(), RenderError>,
    ) -> Result<Self, RenderError> {
        let endpoint = EndpointWatch::register(invalidated, &check_open)?;
        check_open()?;
        let ready = Event::new(false)?;
        let client: IAudioClient =
            native(unsafe { endpoint.device.Activate(CLSCTX_INPROC_SERVER, None) })?;
        check_open()?;
        let mix = TaskMemory::new(native(unsafe { client.GetMixFormat() })?)?;
        let format = mix.format()?;
        check_open()?;
        native(unsafe {
            // Both durations are zero for an engine-chosen shared event period.
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                0,
                0,
                mix.0.as_ptr(),
                None,
            )
        })?;
        check_open()?;
        let frames = native(unsafe { client.GetBufferSize() })?;
        format
            .buffer_bytes(frames)
            .ok_or(RenderError::UnsupportedFormat)?;
        native(unsafe { client.SetEventHandle(HANDLE(ready.raw())) })?;
        check_open()?;
        let render = native(unsafe { client.GetService() })?;
        Ok(Self {
            render,
            client,
            ready,
            endpoint,
            format,
            frames,
        })
    }

    fn queue(&self, frames: u32, resampler: &mut Resampler<'_>) -> Result<(), RenderError> {
        let bytes = self
            .format
            .buffer_bytes(frames)
            .ok_or(RenderError::Native)?;
        let data = native(unsafe { self.render.GetBuffer(frames) })?;
        let packet = Packet(Some(&self.render));
        if data.is_null() {
            return Err(RenderError::Native);
        }
        // SAFETY: WASAPI lends writable storage for exactly the requested
        // interleaved frames. Each byte is initialized before ReleaseBuffer.
        let dest = unsafe { slice::from_raw_parts_mut(data.cast::<MaybeUninit<u8>>(), bytes) };
        resampler.write(dest);
        packet.release(frames)
    }

    fn start(&self) -> Result<Running<'_>, RenderError> {
        native(unsafe { self.client.Start() })?;
        Ok(Running(Some(&self.client)))
    }

    fn close(mut self) -> Result<(), RenderError> {
        self.endpoint.unregister()
    }
}

struct Packet<'a>(Option<&'a IAudioRenderClient>);

impl Packet<'_> {
    fn release(mut self, frames: u32) -> Result<(), RenderError> {
        let render = self.0.take().expect("unreleased render buffer");
        native(unsafe { render.ReleaseBuffer(frames, 0) })
    }
}

impl Drop for Packet<'_> {
    fn drop(&mut self) {
        if let Some(render) = self.0.take() {
            let _ = unsafe { render.ReleaseBuffer(0, 0) };
        }
    }
}

struct Running<'a>(Option<&'a IAudioClient>);

impl Running<'_> {
    fn stop_and_reset(mut self) -> Result<(), RenderError> {
        self.clean_up()
    }

    fn clean_up(&mut self) -> Result<(), RenderError> {
        let Some(client) = self.0.take() else {
            return Ok(());
        };
        let stopped = native(unsafe { client.Stop() });
        let reset = native(unsafe { client.Reset() });
        stopped.and(reset)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let _ = self.clean_up();
    }
}

struct TaskMemory<T>(NonNull<T>);

impl<T> TaskMemory<T> {
    fn new(ptr: *mut T) -> Result<Self, RenderError> {
        NonNull::new(ptr).map(Self).ok_or(RenderError::Native)
    }
}

impl<T> Drop for TaskMemory<T> {
    fn drop(&mut self) {
        // Both GetMixFormat and GetId allocate their results with CoTaskMemAlloc.
        unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast())) };
    }
}

impl TaskMemory<WAVEFORMATEX> {
    fn format(&self) -> Result<Format, RenderError> {
        const _: () = assert!(size_of::<WAVEFORMATEX>() == HEADER_BYTES);
        const _: () = assert!(size_of::<WAVEFORMATEXTENSIBLE>() == HEADER_BYTES + EXTENSION_BYTES);
        let ptr = self.0.as_ptr();
        // SAFETY: GetMixFormat returns at least WAVEFORMATEX and includes
        // the fixed extension for the matching tag and extension size.
        let header = unsafe { ptr.read_unaligned() };
        let bytes = match (header.wFormatTag, usize::from(header.cbSize)) {
            (_, 0) => HEADER_BYTES,
            (0xfffe, EXTENSION_BYTES) => HEADER_BYTES + EXTENSION_BYTES,
            _ => return Err(RenderError::UnsupportedFormat),
        };
        Format::parse(unsafe { slice::from_raw_parts(ptr.cast(), bytes) })
    }
}

struct EndpointWatch {
    enumerator: IMMDeviceEnumerator,
    device: IMMDevice,
    id: Arc<[u16]>,
    callback: Option<IMMNotificationClient>,
}

impl EndpointWatch {
    fn register(
        invalidated: &Arc<Event>,
        check_open: impl Fn() -> Result<(), RenderError>,
    ) -> Result<Self, RenderError> {
        let enumerator: IMMDeviceEnumerator =
            native(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER) })?;
        check_open()?;
        let device = native(unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) })?;
        check_open()?;
        let id = get_id(&device)?;
        check_open()?;
        let id: Arc<[u16]> = id.wide().into();
        let callback: IMMNotificationClient = EndpointNotification {
            id: id.clone(),
            invalidated: Arc::downgrade(invalidated),
        }
        .into();
        native(unsafe { enumerator.RegisterEndpointNotificationCallback(&callback) })?;
        Ok(Self {
            enumerator,
            device,
            id,
            callback: Some(callback),
        })
    }

    fn verify(&self) -> Result<(), RenderError> {
        let current = native(unsafe {
            self.enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
        })?;
        if get_id(&current)?.wide() != &*self.id
            || native(unsafe { self.device.GetState() })? != DEVICE_STATE_ACTIVE
        {
            return Err(RenderError::DeviceChanged);
        }
        Ok(())
    }

    fn unregister(&mut self) -> Result<(), RenderError> {
        let Some(callback) = self.callback.as_ref() else {
            return Ok(());
        };
        native(unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(callback)
        })?;
        self.callback = None;
        Ok(())
    }
}

impl Drop for EndpointWatch {
    fn drop(&mut self) {
        if self.unregister().is_err() {
            // A failed unregister leaves the registration uncertain. Retain
            // the callback reference, which holds no stream or strong event.
            std::mem::forget(self.callback.take());
        }
    }
}

fn get_id(device: &IMMDevice) -> Result<TaskMemory<u16>, RenderError> {
    let id = native(unsafe { device.GetId() })?;
    TaskMemory::new(id.0)
}

impl TaskMemory<u16> {
    fn wide(&self) -> &[u16] {
        // SAFETY: IMMDevice::GetId returned an owned, NUL-terminated ID.
        let length = unsafe { PCWSTR(self.0.as_ptr()).as_wide().len() };
        unsafe { slice::from_raw_parts(self.0.as_ptr(), length) }
    }
}

#[windows::core::implement(IMMNotificationClient)]
struct EndpointNotification {
    id: Arc<[u16]>,
    invalidated: Weak<Event>,
}

impl EndpointNotification {
    fn matches(&self, id: &PCWSTR) -> bool {
        // SAFETY: MMDevice supplies NUL-terminated endpoint IDs to callbacks.
        !id.is_null() && unsafe { id.as_wide() } == &*self.id
    }

    fn signal(&self) {
        if let Some(event) = self.invalidated.upgrade() {
            event.signal();
        }
    }
}

#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for EndpointNotification_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if state != DEVICE_STATE_ACTIVE && self.matches(id) {
            self.signal();
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        if self.matches(id) {
            self.signal();
        }
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eMultimedia {
            self.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

fn native<T>(result: windows::core::Result<T>) -> Result<T, RenderError> {
    result.map_err(|error| match error.code() {
        AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_RESOURCES_INVALIDATED => {
            RenderError::DeviceChanged
        }
        _ => RenderError::Native,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{pcm::fixture_format, tests::clip};
    use super::*;
    use std::cell::Cell;
    use windows::Win32::Media::Audio::{eCapture, eCommunications};
    use windows::core::w;

    #[test]
    fn fake_sink_drains_final_padding_and_stops_before_touching_invalidated_sink() {
        let clip = clip(&[1, 2, 3]);
        let format = Format::parse(&fixture_format(1, 44_100, 1, 16)).unwrap();
        let mut resampler = Resampler::new(&clip, &format);
        let mut padded = [1, 0, 2, 0].into_iter();
        let mut batches = Vec::new();
        let ready = Cell::new(0);
        let capacity = 4;
        assert_eq!(
            pump(
                capacity,
                &mut resampler,
                || {
                    ready.set(ready.get() + 1);
                    Ok(())
                },
                || Ok(padded.next().unwrap()),
                |frames, resampler| {
                    batches.push(frames);
                    resampler.write(&mut [MaybeUninit::uninit(); 8][..frames as usize * 2]);
                    Ok(())
                },
            ),
            Ok(())
        );
        assert_eq!(ready.get(), 4);
        assert_eq!(batches, [3, 3]);
        assert_eq!(
            pump(
                capacity,
                &mut resampler,
                || Err(RenderError::DeviceChanged),
                || panic!("invalidated endpoint touched"),
                |_, _| panic!("invalidated endpoint touched"),
            ),
            Err(RenderError::DeviceChanged)
        );
    }

    #[test]
    fn render_watch_targets_only_the_selected_device_and_multimedia_render_flow() {
        let invalidated = Arc::new(Event::new(true).unwrap());
        let id = w!("fake-speakers");
        let other = w!("fake-other-device");
        let callback: IMMNotificationClient = EndpointNotification {
            id: unsafe { id.as_wide() }.into(),
            invalidated: Arc::downgrade(&invalidated),
        }
        .into();
        unsafe {
            callback.OnDeviceRemoved(other).unwrap();
            callback
                .OnDeviceStateChanged(id, DEVICE_STATE_ACTIVE)
                .unwrap();
            callback
                .OnDefaultDeviceChanged(eCapture, eMultimedia, other)
                .unwrap();
            callback
                .OnDefaultDeviceChanged(eRender, eCommunications, other)
                .unwrap();
        }
        assert_eq!(invalidated.check(), Ok(()));
        unsafe {
            callback
                .OnDefaultDeviceChanged(eRender, eMultimedia, other)
                .unwrap()
        };
        assert_eq!(invalidated.check(), Err(RenderError::Cancelled));
    }
}
