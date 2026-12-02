//! WASAPI shared-mode loopback capture of the default or selected render endpoint.

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::*;

use crate::audio::{AudioDevice, CHANNELS, SAMPLE_RATE};
use crate::{HostError, Result};

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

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
            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(AudioDevice { id, name, is_default });
        }
    }
    out
}

pub struct LoopbackCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

// COM pointers created in the MTA; used from a single dedicated thread.
unsafe impl Send for LoopbackCapture {}

impl LoopbackCapture {
    /// Initialises COM (MTA) on the calling thread; call from the thread that
    /// will later call `poll`. Falls back to the default render endpoint if
    /// `device_id` is `None` or no longer active.
    pub fn new(device_id: Option<&str>) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = match device_id.filter(|s| !s.is_empty()) {
                Some(id) => {
                    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    match enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                        Ok(d) => d,
                        Err(_) => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
                    }
                }
                None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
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
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                1_000_000, // 100 ms buffer, in 100 ns units
                0,
                &fmt,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture })
        }
    }

    /// Appends all currently available samples (interleaved f32) to `out`.
    /// Note: loopback delivers NO packets while nothing is playing; callers
    /// must tolerate gaps (or inject silence to keep a steady cadence).
    pub fn poll(&mut self, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            loop {
                let n = self.capture.GetNextPacketSize()?;
                if n == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let samples = frames as usize * CHANNELS;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    out.extend(std::iter::repeat(0.0f32).take(samples));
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
        }
    }
}

#[allow(dead_code)]
fn _unused(_: HostError) {}
