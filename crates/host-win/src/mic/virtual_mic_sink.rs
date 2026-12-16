//! Virtual Microphone sink abstraction (`VirtualMicSink`) and Phase 1 WASAPI VB-CABLE backend.
//!
//! Phase 1 injects decoded 48 kHz mono PCM into VB-CABLE (`CABLE Input` / `VBAUDIOVACWDM`) via
//! [`WasapiCableSink`] using WASAPI Shared Mode Event-Driven (`IAudioClient3::InitializeSharedAudioStream`
//! at minimum supported period with fallback to `IAudioClient::Initialize`, thread priority
//! elevated via `AvSetMmThreadCharacteristicsW("Pro Audio")`).
//!
//! Phase 2 (`RingBufferDriverSink` / ACX kernel virtual microphone driver) drops in cleanly by
//! implementing [`VirtualMicSink`] without touching Android or the wire protocol.

use crate::mic::{MIC_CHANNELS, MIC_SAMPLE_RATE};
use crate::Result;

/// VB-CABLE factory default `MaxLatency` (7168 samples ≈ 149.3 ms @ 48 kHz).
pub const VBCABLE_DEFAULT_MAX_LATENCY: u32 = 7168;
/// Latency samples at or above which the host flags `vbcable_latency_warning = true`.
pub const VBCABLE_LATENCY_WARNING_THRESHOLD: u32 = 4096;
/// Recommended VB-CABLE `MaxLatency` range for low-latency voice (< 60 ms end-to-end).
pub const VBCABLE_RECOMMENDED_MIN_LATENCY: u32 = 1024;
pub const VBCABLE_RECOMMENDED_MAX_LATENCY: u32 = 1536;

/// Detection result for VB-CABLE installation and latency configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VbCableStatus {
    pub installed: bool,
    pub endpoint_id: Option<String>,
    pub endpoint_name: Option<String>,
    pub max_latency_samples: u32,
    pub latency_warning: bool,
}

/// Evaluates whether the reported VB-CABLE `MaxLatency` (in samples) should trigger a GUI warning.
pub fn evaluate_vbcable_latency_warning(installed: bool, max_latency_samples: u32) -> bool {
    installed && max_latency_samples >= VBCABLE_LATENCY_WARNING_THRESHOLD
}

/// Backend-agnostic sink for decoded 48 kHz mono `f32` microphone PCM frames.
///
/// Phase 1 uses [`WasapiCableSink`] (VB-CABLE). Phase 2 will implement `RingBufferDriverSink`
/// against a custom ACX virtual audio driver using the exact same trait boundary.
pub trait VirtualMicSink: Send {
    /// Writes mono 48 kHz `f32` samples (`-1.0..=1.0`) to the virtual microphone backend.
    fn write_pcm(&mut self, samples: &[f32]) -> Result<()>;

    /// Target sample rate in Hz (default 48,000).
    fn sample_rate(&self) -> u32 {
        MIC_SAMPLE_RATE
    }

    /// Expected input channel count (default 1 = mono).
    fn channels(&self) -> usize {
        MIC_CHANNELS
    }

    /// Human-readable backend identifier (e.g., `"wasapi-vbcable"`, `"acx-ringbuf"`, `"null"`).
    fn backend_name(&self) -> &'static str;

    /// Current output buffer fill ratio in `0.0..=1.0` if available from the backend.
    fn buffer_fill_ratio(&self) -> Option<f32> {
        None
    }

    /// Flushes or resets buffered audio (e.g. on source failover).
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Cross-platform no-op sink useful for unit tests and headless fallback when VB-CABLE is absent.
#[derive(Debug, Default)]
pub struct NullMicSink {
    pub samples_written: u64,
    pub last_frame: Vec<f32>,
}

impl NullMicSink {
    pub fn new() -> Self {
        Self::default()
    }
}

impl VirtualMicSink for NullMicSink {
    fn write_pcm(&mut self, samples: &[f32]) -> Result<()> {
        self.samples_written = self.samples_written.saturating_add(samples.len() as u64);
        self.last_frame.clear();
        self.last_frame.extend_from_slice(samples);
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "null"
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use crate::mic::device_guard::{
        device_id_string, is_vbcable_endpoint, is_vbcable_endpoint_name, is_vbcable_mmdevice,
        read_device_prop_string,
    };
    use crate::HostError;
    use std::ffi::c_void;
    use windows::core::{w, GUID, Interface, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, HANDLE, PROPERTYKEY, WAIT_OBJECT_0,
    };
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::*;
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
        WaitForSingleObject,
    };

    const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };

    /// Reads VB-CABLE `MaxLatency` DWORD from known VB-Audio registry locations.
    fn read_vbcable_max_latency_registry() -> Option<u32> {
        use winreg::{enums::*, RegKey};
        let candidates: [(winreg::HKEY, &str); 5] = [
            (HKEY_CURRENT_USER, r"Software\VB-Audio\VBCABLE"),
            (HKEY_LOCAL_MACHINE, r"SOFTWARE\VB-Audio\VBCABLE"),
            (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\VB-Audio\VBCABLE"),
            (
                HKEY_LOCAL_MACHINE,
                r"SYSTEM\CurrentControlSet\Services\VBAudioVACWDM\Parameters",
            ),
            (
                HKEY_LOCAL_MACHINE,
                r"SYSTEM\CurrentControlSet\Services\VBAudioVACWDM",
            ),
        ];
        for (root, subkey) in candidates {
            if let Ok(key) = RegKey::predef(root).open_subkey_with_flags(subkey, KEY_READ) {
                for val_name in ["MaxLatency", "maxlatency", "InternalLatency"] {
                    if let Ok(v) = key.get_value::<u32, _>(val_name) {
                        if v > 0 {
                            return Some(v);
                        }
                    }
                }
            }
        }
        None
    }

    fn find_vbcable_render_endpoint(
        enumerator: &IMMDeviceEnumerator,
    ) -> Option<(IMMDevice, String, String)> {
        unsafe {
            let col = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .ok()?;
            let count = col.GetCount().unwrap_or(0);
            let mut fallback: Option<(IMMDevice, String, String)> = None;
            for i in 0..count {
                let Ok(dev) = col.Item(i) else { continue };
                let id = device_id_string(&dev).unwrap_or_default();
                let name = read_device_prop_string(&dev, &PKEY_DEVICE_FRIENDLY_NAME)
                    .unwrap_or_default();
                if name.to_ascii_lowercase().contains("cable input") {
                    return Some((dev, id, name));
                }
                if fallback.is_none()
                    && (is_vbcable_mmdevice(&dev)
                        || is_vbcable_endpoint_name(&name)
                        || is_vbcable_endpoint(&name, &id, None))
                {
                    fallback = Some((dev, id, name));
                }
            }
            fallback
        }
    }

    /// Detects whether VB-CABLE (`CABLE Input` / `VBAUDIOVACWDM`) is installed and reads its
    /// configured `MaxLatency` sample count from the Windows Registry.
    pub fn detect_vbcable_status() -> VbCableStatus {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
                &MMDeviceEnumerator,
                None,
                CLSCTX_ALL,
            ) else {
                return VbCableStatus::default();
            };
            let Some((_dev, id, name)) = find_vbcable_render_endpoint(&enumerator) else {
                return VbCableStatus::default();
            };
            // When VB-CABLE is installed without a customized MaxLatency registry key, its
            // built-in default is 7168 samples (~149 ms), which must trigger the GUI warning.
            let max_latency_samples =
                read_vbcable_max_latency_registry().unwrap_or(VBCABLE_DEFAULT_MAX_LATENCY);
            let latency_warning = evaluate_vbcable_latency_warning(true, max_latency_samples);
            VbCableStatus {
                installed: true,
                endpoint_id: Some(id),
                endpoint_name: Some(name),
                max_latency_samples,
                latency_warning,
            }
        }
    }

    /// WASAPI Shared Mode Event-Driven render sink targeting VB-CABLE (`CABLE Input`).
    pub struct WasapiCableSink {
        client: IAudioClient,
        render: IAudioRenderClient,
        event: Option<HANDLE>,
        mmcss_handle: Option<HANDLE>,
        buffer_frames: u32,
        out_channels: usize,
        endpoint_name: String,
    }

    // COM pointers created in MTA and Win32 handles; used exclusively from the mic worker thread.
    unsafe impl Send for WasapiCableSink {}

    impl WasapiCableSink {
        /// Auto-discovers VB-CABLE Playback Endpoint (`CABLE Input` / `VBAUDIOVACWDM`) and opens
        /// a low-latency 48 kHz Shared Mode Event-Driven WASAPI stream.
        pub fn open() -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let mut task_index = 0u32;
                let mmcss_handle =
                    AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index).ok();

                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let Some((device, _id, endpoint_name)) = find_vbcable_render_endpoint(&enumerator)
                else {
                    if let Some(h) = mmcss_handle {
                        let _ = AvRevertMmThreadCharacteristics(h);
                    }
                    return Err(HostError::Other(
                        "VB-CABLE playback endpoint (CABLE Input / VBAUDIOVACWDM) not found".into(),
                    ));
                };

                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let mut out_channels: usize = MIC_CHANNELS;
                let mut use_event = false;

                // Attempt 1: IAudioClient3::InitializeSharedAudioStream at minimum supported period.
                let mut initialized = false;
                if let Ok(mix_ptr) = client.GetMixFormat() {
                    if !mix_ptr.is_null() {
                        let mix = *mix_ptr;
                        let is_48k_float = mix.nSamplesPerSec == MIC_SAMPLE_RATE
                            && mix.wBitsPerSample == 32
                            && (mix.wFormatTag == 3 || mix.wFormatTag == 0xFFFE)
                            && mix.nChannels >= 1;
                        if is_48k_float {
                            if let Ok(client3) = client.cast::<IAudioClient3>() {
                                let (mut def_p, mut fund_p, mut min_p, mut max_p) = (0u32, 0, 0, 0);
                                if client3
                                    .GetSharedModeEnginePeriod(
                                        mix_ptr,
                                        &mut def_p,
                                        &mut fund_p,
                                        &mut min_p,
                                        &mut max_p,
                                    )
                                    .is_ok()
                                    && min_p > 0
                                    && client3
                                        .InitializeSharedAudioStream(
                                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                            min_p,
                                            mix_ptr,
                                            None,
                                        )
                                        .is_ok()
                                {
                                    out_channels = mix.nChannels as usize;
                                    use_event = true;
                                    initialized = true;
                                }
                            }
                        }
                        CoTaskMemFree(Some(mix_ptr as *const c_void));
                    }
                }

                // Attempt 2: IAudioClient::Initialize (48 kHz mono f32 with AUTOCONVERTPCM + EVENTCALLBACK).
                let fallback_fmt = WAVEFORMATEX {
                    wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
                    nChannels: MIC_CHANNELS as u16,
                    nSamplesPerSec: MIC_SAMPLE_RATE,
                    nAvgBytesPerSec: MIC_SAMPLE_RATE * MIC_CHANNELS as u32 * 4,
                    nBlockAlign: (MIC_CHANNELS * 4) as u16,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                let base_flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

                let client = if initialized {
                    client
                } else if client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        200_000, // 20 ms buffer (100 ns units)
                        0,
                        &fallback_fmt,
                        None,
                    )
                    .is_ok()
                {
                    out_channels = MIC_CHANNELS;
                    use_event = true;
                    client
                } else {
                    // Attempt 3: polling fallback without EVENTCALLBACK.
                    drop(client);
                    let c_poll: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                    c_poll.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        base_flags,
                        200_000,
                        0,
                        &fallback_fmt,
                        None,
                    )?;
                    out_channels = MIC_CHANNELS;
                    use_event = false;
                    c_poll
                };

                let event = if use_event {
                    match CreateEventW(None, false, false, PCWSTR::null()) {
                        Ok(h) => {
                            if let Err(e) = client.SetEventHandle(h) {
                                let _ = CloseHandle(h);
                                if let Some(mh) = mmcss_handle {
                                    let _ = AvRevertMmThreadCharacteristics(mh);
                                }
                                return Err(e.into());
                            }
                            Some(h)
                        }
                        Err(e) => {
                            if let Some(mh) = mmcss_handle {
                                let _ = AvRevertMmThreadCharacteristics(mh);
                            }
                            return Err(e.into());
                        }
                    }
                } else {
                    None
                };

                let buffer_frames = client.GetBufferSize().unwrap_or(960).max(1);
                let render: IAudioRenderClient = match client.GetService() {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some(h) = event {
                            let _ = CloseHandle(h);
                        }
                        if let Some(mh) = mmcss_handle {
                            let _ = AvRevertMmThreadCharacteristics(mh);
                        }
                        return Err(e.into());
                    }
                };
                if let Err(e) = client.Start() {
                    if let Some(h) = event {
                        let _ = CloseHandle(h);
                    }
                    if let Some(mh) = mmcss_handle {
                        let _ = AvRevertMmThreadCharacteristics(mh);
                    }
                    return Err(e.into());
                }

                Ok(Self {
                    client,
                    render,
                    event,
                    mmcss_handle,
                    buffer_frames,
                    out_channels: out_channels.max(1),
                    endpoint_name,
                })
            }
        }

        pub fn endpoint_name(&self) -> &str {
            &self.endpoint_name
        }
    }

    impl VirtualMicSink for WasapiCableSink {
        fn write_pcm(&mut self, samples: &[f32]) -> Result<()> {
            if samples.is_empty() {
                return Ok(());
            }
            unsafe {
                let mut offset = 0usize;
                let mut retries = 0u32;
                while offset < samples.len() {
                    let padding = match self.client.GetCurrentPadding() {
                        Ok(p) => p,
                        Err(e)
                            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                                || e.code() == AUDCLNT_E_RESOURCES_INVALIDATED =>
                        {
                            return Err(HostError::Os(format!(
                                "VB-CABLE WASAPI endpoint invalidated: {e}"
                            )));
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let avail = self.buffer_frames.saturating_sub(padding) as usize;
                    if avail == 0 {
                        retries += 1;
                        if retries > 4 {
                            // Drop overflow cleanly rather than blocking the real-time pipeline.
                            return Ok(());
                        }
                        if let Some(h) = self.event {
                            let res = WaitForSingleObject(h, 15);
                            if res != WAIT_OBJECT_0 {
                                return Ok(());
                            }
                        } else {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        continue;
                    }
                    let to_write = avail.min(samples.len() - offset);
                    let ptr = self.render.GetBuffer(to_write as u32)? as *mut f32;
                    if !ptr.is_null() {
                        if self.out_channels == 1 {
                            let dst = std::slice::from_raw_parts_mut(ptr, to_write);
                            dst.copy_from_slice(&samples[offset..offset + to_write]);
                        } else {
                            let total = to_write * self.out_channels;
                            let dst = std::slice::from_raw_parts_mut(ptr, total);
                            for (i, &s) in samples[offset..offset + to_write].iter().enumerate() {
                                let base = i * self.out_channels;
                                for ch in 0..self.out_channels {
                                    dst[base + ch] = s;
                                }
                            }
                        }
                    }
                    self.render.ReleaseBuffer(to_write as u32, 0)?;
                    offset += to_write;
                }
            }
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "wasapi-vbcable"
        }

        fn buffer_fill_ratio(&self) -> Option<f32> {
            unsafe {
                let padding = self.client.GetCurrentPadding().ok()?;
                Some((padding as f32 / self.buffer_frames as f32).clamp(0.0, 1.0))
            }
        }

        fn flush(&mut self) -> Result<()> {
            unsafe {
                let _ = self.client.Stop();
                let _ = self.client.Reset();
                let _ = self.client.Start();
            }
            Ok(())
        }
    }

    impl Drop for WasapiCableSink {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
                if let Some(h) = self.event.take() {
                    let _ = CloseHandle(h);
                }
                if let Some(mh) = self.mmcss_handle.take() {
                    let _ = AvRevertMmThreadCharacteristics(mh);
                }
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::{detect_vbcable_status, WasapiCableSink};

#[cfg(not(windows))]
pub fn detect_vbcable_status() -> VbCableStatus {
    VbCableStatus::default()
}

/// Non-Windows stub sink so Linux tests and cross-platform builds compile cleanly.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct WasapiCableSink {
    frames_written: u64,
}

#[cfg(not(windows))]
impl WasapiCableSink {
    pub fn open() -> Result<Self> {
        Ok(Self { frames_written: 0 })
    }

    pub fn endpoint_name(&self) -> &str {
        "stub-vbcable"
    }

    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }
}

#[cfg(not(windows))]
impl VirtualMicSink for WasapiCableSink {
    fn write_pcm(&mut self, samples: &[f32]) -> Result<()> {
        self.frames_written = self.frames_written.saturating_add(samples.len() as u64);
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "wasapi-vbcable-stub"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vbcable_latency_warning_rules() {
        assert!(!evaluate_vbcable_latency_warning(false, VBCABLE_DEFAULT_MAX_LATENCY));
        assert!(evaluate_vbcable_latency_warning(true, VBCABLE_DEFAULT_MAX_LATENCY));
        assert!(evaluate_vbcable_latency_warning(true, VBCABLE_LATENCY_WARNING_THRESHOLD));
        assert!(!evaluate_vbcable_latency_warning(true, VBCABLE_RECOMMENDED_MAX_LATENCY));
        assert!(!evaluate_vbcable_latency_warning(true, VBCABLE_RECOMMENDED_MIN_LATENCY));
        assert!(!evaluate_vbcable_latency_warning(true, 4095));
    }

    #[test]
    fn null_sink_implements_trait_and_counts_samples() {
        let mut sink = NullMicSink::new();
        assert_eq!(sink.sample_rate(), 48_000);
        assert_eq!(sink.channels(), 1);
        assert_eq!(sink.backend_name(), "null");
        let frame = [0.25f32; 480];
        sink.write_pcm(&frame).unwrap();
        assert_eq!(sink.samples_written, 480);
        assert_eq!(sink.last_frame.len(), 480);
    }
}
