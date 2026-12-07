//! Windows binding for the capture owner. The notification callback can run on
//! a COM thread and only signals an event. All stream calls stay on the owner.

use super::pcm::{EXTENSION_BYTES, Format, Pcm, WAVEFORMATEX_BYTES};
use super::{CaptureError, Event};
use std::mem::size_of;
use std::ptr::{NonNull, null_mut};
use std::slice;
use std::sync::{Arc, Weak};
use windows::Win32::Foundation::{HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture,
    eMultimedia,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::PCWSTR;

pub(super) struct Apartment(std::marker::PhantomData<*mut ()>);

impl Apartment {
    pub(super) fn init() -> Result<Self, CaptureError> {
        native("CoInitializeEx", unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()
        })?;
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // Balances each successful initialization, including S_FALSE.
        unsafe { CoUninitialize() };
    }
}

pub(super) struct Stream {
    // Drop the capture service and audio client before closing the stream event.
    capture: IAudioCaptureClient,
    client: IAudioClient,
    ready: Event,
    endpoint: EndpointWatch,
    format: Format,
    buffer_frames: u32,
    started: bool,
}

impl Stream {
    pub(super) fn open(
        invalidated: &Arc<Event>,
        check_open: impl Fn() -> Result<(), CaptureError>,
    ) -> Result<Self, CaptureError> {
        let endpoint = EndpointWatch::register(invalidated, &check_open)?;
        check_open()?;
        let ready = Event::new(false)?;
        let client: IAudioClient = native("IMMDevice::Activate", unsafe {
            endpoint.device.Activate(CLSCTX_INPROC_SERVER, None)
        })?;
        check_open()?;

        let mix = TaskMemory::new(native("IAudioClient::GetMixFormat", unsafe {
            client.GetMixFormat()
        })?)
        .ok_or(CaptureError::UnsupportedFormat)?;
        let format = validate_mix_format(&mix)?;
        check_open()?;
        native("IAudioClient::Initialize", unsafe {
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
        let buffer_frames = native("IAudioClient::GetBufferSize", unsafe {
            client.GetBufferSize()
        })?;
        if buffer_frames == 0 || format.packet_bytes(buffer_frames).is_none() {
            return Err(CaptureError::DeviceBuffer);
        }
        native("IAudioClient::SetEventHandle", unsafe {
            client.SetEventHandle(HANDLE(ready.raw()))
        })?;
        let capture = native("IAudioClient::GetService", unsafe { client.GetService() })?;
        Ok(Self {
            capture,
            client,
            ready,
            endpoint,
            format,
            buffer_frames,
            started: false,
        })
    }

    pub(super) fn format(&self) -> Format {
        self.format
    }

    pub(super) fn ready(&self) -> &Event {
        &self.ready
    }

    pub(super) fn verify_endpoint(&self) -> Result<(), CaptureError> {
        self.endpoint.verify()
    }

    pub(super) fn start(&mut self) -> Result<(), CaptureError> {
        native("IAudioClient::Start", unsafe { self.client.Start() })?;
        self.started = true;
        Ok(())
    }

    pub(super) fn stop(&mut self) -> Result<(), CaptureError> {
        if std::mem::take(&mut self.started) {
            native("IAudioClient::Stop", unsafe { self.client.Stop() })?;
        }
        Ok(())
    }

    pub(super) fn close(mut self) -> Result<(), CaptureError> {
        self.endpoint.unregister()
    }

    /// Consume at most one packet. The buffer guard also releases on unwind.
    pub(super) fn read_packet(&self, pcm: &mut Pcm) -> Result<bool, CaptureError> {
        let next = native("IAudioCaptureClient::GetNextPacketSize", unsafe {
            self.capture.GetNextPacketSize()
        })?;
        if next == 0 {
            return Ok(false);
        }
        if next > self.buffer_frames {
            return Err(CaptureError::InvalidPacket);
        }

        let (mut data, mut frames, mut flags) = (null_mut(), 0, 0);
        native("IAudioCaptureClient::GetBuffer", unsafe {
            self.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
        })?;
        if frames == 0 {
            // AUDCLNT_S_BUFFER_EMPTY leaves no packet to release.
            return Ok(false);
        }
        let packet = Packet {
            capture: &self.capture,
            frames,
        };
        // SAFETY: GetBuffer succeeded and packet holds its borrow open.
        let result = unsafe { self.convert_packet(pcm, data, frames, flags, next) };
        packet.release()?;
        result?;
        Ok(true)
    }

    // `data` is the WASAPI packet (possibly null when silent), kept borrowed
    // for the duration of this call.
    unsafe fn convert_packet(
        &self,
        pcm: &mut Pcm,
        data: *mut u8,
        frames: u32,
        flags: u32,
        expected_frames: u32,
    ) -> Result<(), CaptureError> {
        const SILENT: u32 = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
        const DISCONTINUITY: u32 = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;
        // The resampler uses complete frames and does not read WASAPI timestamps.
        const TIMESTAMP_ERROR: u32 = AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32;
        if frames != expected_frames || flags & !(SILENT | DISCONTINUITY | TIMESTAMP_ERROR) != 0 {
            return Err(CaptureError::InvalidPacket);
        }
        let bytes = self
            .format
            .packet_bytes(frames)
            .ok_or(CaptureError::InvalidPacket)?;
        let data = if flags & SILENT != 0 {
            None
        } else {
            if data.is_null() {
                return Err(CaptureError::InvalidPacket);
            }
            // SAFETY: WASAPI lends these complete negotiated frames until
            // ReleaseBuffer. The frame count and resulting span are bounded.
            Some(unsafe { slice::from_raw_parts(data, bytes) })
        };
        pcm.push(frames, data, flags & DISCONTINUITY != 0)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.stop();
        let _ = self.endpoint.unregister();
    }
}

struct Packet<'a> {
    capture: &'a IAudioCaptureClient,
    frames: u32,
}

impl Packet<'_> {
    fn release(mut self) -> Result<(), CaptureError> {
        let frames = std::mem::take(&mut self.frames);
        native("IAudioCaptureClient::ReleaseBuffer", unsafe {
            self.capture.ReleaseBuffer(frames)
        })
    }
}

impl Drop for Packet<'_> {
    fn drop(&mut self) {
        if self.frames != 0 {
            let _ = unsafe { self.capture.ReleaseBuffer(self.frames) };
        }
    }
}

struct TaskMemory<T>(NonNull<T>);

impl<T> TaskMemory<T> {
    fn new(ptr: *mut T) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }
}

impl<T> Drop for TaskMemory<T> {
    fn drop(&mut self) {
        // Both GetMixFormat and GetId allocate their results with CoTaskMemAlloc.
        unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast())) };
    }
}

fn validate_mix_format(mix: &TaskMemory<WAVEFORMATEX>) -> Result<Format, CaptureError> {
    const _: () = assert!(size_of::<WAVEFORMATEX>() == WAVEFORMATEX_BYTES);
    const _: () =
        assert!(size_of::<WAVEFORMATEXTENSIBLE>() == WAVEFORMATEX_BYTES + EXTENSION_BYTES);
    let ptr = mix.0.as_ptr();
    // SAFETY: GetMixFormat returns at least WAVEFORMATEX. Only the documented
    // fixed WAVEFORMATEXTENSIBLE suffix is read for a matching tag and size.
    let header = unsafe { ptr.read_unaligned() };
    let bytes = match (header.wFormatTag, usize::from(header.cbSize)) {
        (_, 0) => WAVEFORMATEX_BYTES,
        (0xfffe, EXTENSION_BYTES) => WAVEFORMATEX_BYTES + EXTENSION_BYTES,
        _ => return Err(CaptureError::UnsupportedFormat),
    };
    Format::parse(unsafe { slice::from_raw_parts(ptr.cast(), bytes) })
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
        check_open: impl Fn() -> Result<(), CaptureError>,
    ) -> Result<Self, CaptureError> {
        let enumerator: IMMDeviceEnumerator =
            native("CoCreateInstance(MMDeviceEnumerator)", unsafe {
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
            })?;
        check_open()?;
        let device = default_endpoint(&enumerator)?;
        let id = get_id(&device)?;
        check_open()?;
        let id: Arc<[u16]> = id_slice(&id).into();
        let callback: IMMNotificationClient = EndpointNotification {
            id: id.clone(),
            invalidated: Arc::downgrade(invalidated),
        }
        .into();
        native(
            "IMMDeviceEnumerator::RegisterEndpointNotificationCallback",
            unsafe { enumerator.RegisterEndpointNotificationCallback(&callback) },
        )?;
        Ok(Self {
            enumerator,
            device,
            id,
            callback: Some(callback),
        })
    }

    fn verify(&self) -> Result<(), CaptureError> {
        let current = default_endpoint(&self.enumerator)?;
        let id = get_id(&current)?;
        let state = native("IMMDevice::GetState", unsafe { self.device.GetState() })?;
        if id_slice(&id) != &*self.id || state != DEVICE_STATE_ACTIVE {
            return Err(CaptureError::DeviceChanged);
        }
        Ok(())
    }

    fn unregister(&mut self) -> Result<(), CaptureError> {
        let Some(callback) = self.callback.take() else {
            return Ok(());
        };
        let result = native(
            "IMMDeviceEnumerator::UnregisterEndpointNotificationCallback",
            unsafe {
                self.enumerator
                    .UnregisterEndpointNotificationCallback(&callback)
            },
        );
        if result.is_err() {
            // A failed unregister leaves the registration uncertain. Preserve
            // the callback reference so a late call cannot use freed memory.
            // Its weak event reference keeps no handle or stream alive.
            std::mem::forget(callback);
        }
        result
    }
}

impl Drop for EndpointWatch {
    fn drop(&mut self) {
        let _ = self.unregister();
    }
}

fn default_endpoint(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice, CaptureError> {
    native("IMMDeviceEnumerator::GetDefaultAudioEndpoint", unsafe {
        enumerator.GetDefaultAudioEndpoint(eCapture, eMultimedia)
    })
}

fn get_id(device: &IMMDevice) -> Result<TaskMemory<u16>, CaptureError> {
    let id = native("IMMDevice::GetId", unsafe { device.GetId() })?;
    TaskMemory::new(id.0).ok_or(CaptureError::DeviceChanged)
}

fn id_slice(id: &TaskMemory<u16>) -> &[u16] {
    // SAFETY: GetId returns a NUL-terminated UTF-16 string, owned by id.
    let length = unsafe { PCWSTR(id.0.as_ptr()).as_wide().len() };
    unsafe { slice::from_raw_parts(id.0.as_ptr(), length) }
}

#[windows::core::implement(IMMNotificationClient)]
struct EndpointNotification {
    id: Arc<[u16]>,
    invalidated: Weak<Event>,
}

impl EndpointNotification {
    fn matches(&self, id: &PCWSTR) -> bool {
        // SAFETY: MMDevice supplies a NUL-terminated endpoint ID to callbacks.
        !id.is_null() && unsafe { id.as_wide() } == &*self.id
    }

    fn signal(&self) {
        if let Some(event) = self.invalidated.upgrade() {
            let _ = event.signal();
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
        if flow == eCapture && role == eMultimedia {
            self.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

fn native<T>(call: &'static str, result: windows::core::Result<T>) -> Result<T, CaptureError> {
    result.map_err(|error| CaptureError::Wasapi {
        call,
        code: error.code().0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::{DEVICE_STATE_DISABLED, eCommunications, eRender};
    use windows::core::w;

    #[test]
    fn endpoint_notifications_filter_flow_role_and_device_identity() {
        let id = w!("fake-microphone");
        let other = w!("fake-other-device");
        for relevant_event in 0..3 {
            let invalidated = Arc::new(Event::new(true).unwrap());
            let callback: IMMNotificationClient = EndpointNotification {
                id: unsafe { id.as_wide() }.into(),
                invalidated: Arc::downgrade(&invalidated),
            }
            .into();

            // Invoke the local callback object directly with synthetic IDs.
            unsafe {
                callback.OnDeviceRemoved(other).unwrap();
                callback
                    .OnDeviceStateChanged(id, DEVICE_STATE_ACTIVE)
                    .unwrap();
                callback
                    .OnDeviceStateChanged(other, DEVICE_STATE_DISABLED)
                    .unwrap();
                callback
                    .OnDefaultDeviceChanged(eRender, eMultimedia, other)
                    .unwrap();
                callback
                    .OnDefaultDeviceChanged(eCapture, eCommunications, other)
                    .unwrap();
            }
            assert!(!invalidated.is_set().unwrap());
            unsafe {
                match relevant_event {
                    0 => callback.OnDeviceRemoved(id),
                    1 => callback.OnDeviceStateChanged(id, DEVICE_STATE_DISABLED),
                    _ => callback.OnDefaultDeviceChanged(eCapture, eMultimedia, PCWSTR::null()),
                }
                .unwrap();
            }
            assert!(invalidated.is_set().unwrap());
        }
    }
}
