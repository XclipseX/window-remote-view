//! WASAPI shared-mode loopback capture of the default or selected render endpoint.
//!
//! Uses event-driven mode (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK` + `WaitForMultipleObjects`)
//! to eliminate ~200 CPU wakeups/s during silence, with automatic fallback to 5 ms polling
//! if an audio driver rejects `EVENTCALLBACK`. When tracking the default render device,
//! registers an `IMMNotificationClient` callback to reopen immediately on endpoint switches.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::{implement, GUID, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, PROPERTYKEY, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::audio::{AudioDevice, CHANNELS, SAMPLE_RATE};
use crate::{HostError, Result};

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Wait timeout in event-driven mode: low enough for prompt shutdown (< 250 ms) while keeping
/// idle CPU wakeups near zero (~4/s instead of ~200/s) when no audio is playing.
const EVENT_WAIT_MS: u32 = 250;

pub fn list_audio_outputs() -> Vec<AudioDevice> {
    let mut out = Vec::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return out;
        };
        let default_id = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .and_then(|d| d.GetId())
            .ok()
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            });
        let Ok(col) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = col.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = col.Item(i) else { continue };
            let Ok(id_pw) = dev.GetId() else { continue };
            let id = id_pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id_pw.0 as *const _));
            if id.is_empty() {
                continue;
            }
            let name = dev
                .OpenPropertyStore(STGM_READ)
                .and_then(|st| st.GetValue(&PKEY_DEVICE_FRIENDLY_NAME))
                .ok()
                .and_then(|pv| {
                    let s = PropVariantToStringAlloc(&pv).ok().map(|p| {
                        let s = p.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(p.0 as *const _));
                        s
                    });
                    drop(pv);
                    s
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.clone());
            // Layer 3 hard-blacklist: never offer VB-CABLE as a downlink loopback capture target.
            if crate::mic::device_guard::is_vbcable_endpoint_name(&name)
                || crate::mic::device_guard::is_vbcable_mmdevice(&dev)
            {
                continue;
            }
            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(AudioDevice { id, name, is_default });
        }
    }
    out
}

#[implement(IMMNotificationClient)]
struct DefaultDeviceNotifier {
    /// Raw Win32 event handle signaled when the default console render endpoint changes.
    /// Owned by `LoopbackCapture`, which unregisters this callback before closing the handle.
    change_event: isize,
}

impl IMMNotificationClient_Impl for DefaultDeviceNotifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            // SAFETY: `change_event` stays valid until `UnregisterEndpointNotificationCallback`
            // completes in `LoopbackCapture::drop`.
            unsafe {
                let _ = SetEvent(HANDLE(self.change_event as *mut core::ffi::c_void));
            }
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

pub struct LoopbackCapture {
    enumerator: IMMDeviceEnumerator,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Event signaled by WASAPI when a new loopback packet is ready (`None` in 5 ms polling fallback).
    audio_event: Option<HANDLE>,
    /// Event signaled by `IMMNotificationClient` when the default render endpoint changes.
    device_change_event: Option<HANDLE>,
    notifier: Option<IMMNotificationClient>,
}

// COM pointers created in the MTA and Win32 event handles; used from a single dedicated thread.
unsafe impl Send for LoopbackCapture {}

impl LoopbackCapture {
    /// Initialises COM (MTA) on the calling thread; call from the thread that
    /// will later call `wait_and_poll` / `poll`. Falls back to the default render endpoint if
    /// `device_id` is `None` or no longer active.
    pub fn new(device_id: Option<&str>) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let follow_default = device_id.filter(|s| !s.is_empty()).is_none();
            let candidate = match device_id.filter(|s| !s.is_empty()) {
                Some(id) => {
                    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    match enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                        Ok(d) => d,
                        Err(_) => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
                    }
                }
                None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
            };
            // Layer 3 hard-blacklist: NEVER loopback-capture CABLE Input / VB-CABLE endpoints
            // (prevents acoustic feedback loops when Virtual Microphone is active).
            let device = if crate::mic::device_guard::is_vbcable_mmdevice(&candidate) {
                crate::control::log(
                    crate::control::Level::Warn,
                    "audio: loopback refused VB-CABLE endpoint (anti-feedback blacklist); selecting real speaker",
                );
                let col = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
                let count = col.GetCount().unwrap_or(0);
                let mut real_dev: Option<IMMDevice> = None;
                for i in 0..count {
                    if let Ok(d) = col.Item(i) {
                        if !crate::mic::device_guard::is_vbcable_mmdevice(&d) {
                            real_dev = Some(d);
                            break;
                        }
                    }
                }
                real_dev.ok_or_else(|| {
                    HostError::Os(
                        "no non-VB-CABLE playback endpoint available for loopback capture".into(),
                    )
                })?
            } else {
                candidate
            };

            // Ask for 48 kHz stereo f32 explicitly; AUTOCONVERTPCM lets the
            // audio engine resample/remix from the endpoint mix format.
            let fmt = WAVEFORMATEX {
                wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
                nChannels: CHANNELS as u16,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 4,
                nBlockAlign: (CHANNELS * 4) as u16,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let base_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            // Try event-driven WASAPI first; fall back cleanly to 5 ms polling if the driver
            // rejects AUDCLNT_STREAMFLAGS_EVENTCALLBACK on loopback.
            let (client, audio_event) = {
                let c_ev: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let ev_init = c_ev.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    1_000_000, // 100 ms buffer, in 100 ns units
                    0,
                    &fmt,
                    None,
                );
                match ev_init {
                    Ok(()) => match CreateEventW(None, false, false, PCWSTR::null()) {
                        Ok(h) => match c_ev.SetEventHandle(h) {
                            Ok(()) => (c_ev, Some(h)),
                            Err(e) => {
                                let _ = CloseHandle(h);
                                crate::control::log(
                                    crate::control::Level::Warn,
                                    &format!("audio: SetEventHandle failed ({e}); falling back to 5 ms polling"),
                                );
                                drop(c_ev);
                                let c_poll: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                                c_poll.Initialize(
                                    AUDCLNT_SHAREMODE_SHARED,
                                    base_flags,
                                    1_000_000,
                                    0,
                                    &fmt,
                                    None,
                                )?;
                                (c_poll, None)
                            }
                        },
                        Err(e) => {
                            crate::control::log(
                                crate::control::Level::Warn,
                                &format!("audio: CreateEventW failed ({e}); falling back to 5 ms polling"),
                            );
                            drop(c_ev);
                            let c_poll: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                            c_poll.Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                base_flags,
                                1_000_000,
                                0,
                                &fmt,
                                None,
                            )?;
                            (c_poll, None)
                        }
                    },
                    Err(e) => {
                        crate::control::log(
                            crate::control::Level::Warn,
                            &format!("audio: WASAPI event-driven init rejected ({e}); falling back to 5 ms polling"),
                        );
                        drop(c_ev);
                        let c_poll: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                        c_poll.Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            base_flags,
                            1_000_000,
                            0,
                            &fmt,
                            None,
                        )?;
                        (c_poll, None)
                    }
                }
            };

            let capture: IAudioCaptureClient = match client.GetService() {
                Ok(cap) => cap,
                Err(e) => {
                    if let Some(h) = audio_event {
                        let _ = CloseHandle(h);
                    }
                    return Err(e.into());
                }
            };
            if let Err(e) = client.Start() {
                if let Some(h) = audio_event {
                    let _ = CloseHandle(h);
                }
                return Err(e.into());
            }

            // Register default-endpoint change listener when following the system default output.
            let (device_change_event, notifier) = if follow_default {
                match CreateEventW(None, false, false, PCWSTR::null()) {
                    Ok(h_chg) => {
                        let cb: IMMNotificationClient = DefaultDeviceNotifier {
                            change_event: h_chg.0 as isize,
                        }
                        .into();
                        match enumerator.RegisterEndpointNotificationCallback(&cb) {
                            Ok(()) => (Some(h_chg), Some(cb)),
                            Err(e) => {
                                let _ = CloseHandle(h_chg);
                                crate::control::log(
                                    crate::control::Level::Warn,
                                    &format!("audio: RegisterEndpointNotificationCallback failed ({e})"),
                                );
                                (None, None)
                            }
                        }
                    }
                    Err(_) => (None, None),
                }
            } else {
                (None, None)
            };

            Ok(Self {
                enumerator,
                client,
                capture,
                audio_event,
                device_change_event,
                notifier,
            })
        }
    }

    /// Waits up to `timeout_ms` for either a WASAPI audio buffer event or a default-endpoint
    /// change event. Returns `Ok(true)` if samples may be ready, `Ok(false)` on timeout/stop,
    /// or `Err(...)` when the default audio endpoint changed so the caller reopens immediately.
    pub fn wait_ready(&self, timeout_ms: u32, stop: &AtomicBool) -> Result<bool> {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        unsafe {
            match (self.audio_event, self.device_change_event) {
                (Some(h_audio), Some(h_chg)) => {
                    let handles = [h_audio, h_chg];
                    let res = WaitForMultipleObjects(&handles, false, timeout_ms);
                    if res == WAIT_OBJECT_0 {
                        Ok(true)
                    } else if res == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                        Err(HostError::Os("default audio endpoint changed".into()))
                    } else if res == WAIT_TIMEOUT {
                        Ok(false)
                    } else {
                        Err(HostError::Os(format!("WaitForMultipleObjects failed ({})", res.0)))
                    }
                }
                (Some(h_audio), None) => {
                    let res = WaitForSingleObject(h_audio, timeout_ms);
                    if res == WAIT_OBJECT_0 {
                        Ok(true)
                    } else if res == WAIT_TIMEOUT {
                        Ok(false)
                    } else {
                        Err(HostError::Os(format!("WaitForSingleObject failed ({})", res.0)))
                    }
                }
                (None, Some(h_chg)) => {
                    let res = WaitForSingleObject(h_chg, 5);
                    if res == WAIT_OBJECT_0 {
                        Err(HostError::Os("default audio endpoint changed".into()))
                    } else {
                        Ok(true)
                    }
                }
                (None, None) => {
                    std::thread::sleep(Duration::from_millis(5));
                    Ok(true)
                }
            }
        }
    }

    /// Waits for the next WASAPI event (or device switch) and drains all available samples.
    pub fn wait_and_poll(&mut self, out: &mut Vec<f32>, stop: &AtomicBool) -> Result<()> {
        if !self.wait_ready(EVENT_WAIT_MS, stop)? || stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.poll(out)
    }

    /// Appends all currently available samples (interleaved f32) to `out`.
    /// Note: loopback delivers NO packets while nothing is playing; callers
    /// must tolerate gaps (or inject silence to keep a steady cadence).
    pub fn poll(&mut self, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            loop {
                let n = match self.capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e)
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == AUDCLNT_E_RESOURCES_INVALIDATED =>
                    {
                        return Err(HostError::Os(format!("WASAPI device invalidated: {e}")));
                    }
                    Err(e) => return Err(e.into()),
                };
                if n == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if let Err(e) = self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                        || e.code() == AUDCLNT_E_RESOURCES_INVALIDATED
                    {
                        return Err(HostError::Os(format!("WASAPI device invalidated: {e}")));
                    }
                    return Err(e.into());
                }
                let samples = frames as usize * CHANNELS;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    out.extend(std::iter::repeat_n(0.0f32, samples));
                } else {
                    out.extend_from_slice(std::slice::from_raw_parts(data as *const f32, samples));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            if let Some(cb) = self.notifier.take() {
                let _ = self.enumerator.UnregisterEndpointNotificationCallback(&cb);
            }
            if let Some(h) = self.audio_event.take() {
                let _ = CloseHandle(h);
            }
            if let Some(h) = self.device_change_event.take() {
                let _ = CloseHandle(h);
            }
        }
    }
}
