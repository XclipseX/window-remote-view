//! Three-layer Virtual Microphone device protection (`device_guard`):
//!
//! 1. **Layer 1 (Snapshot):** Records the active real (non-VB-CABLE) Windows Default Playback
//!    Device before/while virtual microphone is active.
//! 2. **Layer 2 (Auto-Restore):** Registers `IMMNotificationClient::OnDefaultDeviceChanged` on
//!    Windows; if Windows or the VB-CABLE installer switches the Default Playback Device to
//!    `CABLE Input` / VB-CABLE, restores the saved real speaker via
//!    `IPolicyConfig::SetDefaultEndpoint` on a helper thread (never synchronously inside the
//!    notification callback, avoiding MMDeviceService deadlocks).
//! 3. **Layer 3 (Hard-Blacklist):** `is_vbcable_endpoint_name` / `is_vbcable_hardware_id` /
//!    `is_vbcable_endpoint` block `LoopbackCapture` (`audio_win.rs`) from ever capturing
//!    VB-CABLE endpoints and creating an acoustic feedback loop.

use crate::Result;

/// Returns `true` when an audio endpoint friendly name belongs to VB-CABLE / VB-Audio Virtual Cable.
///
/// Used as Layer 3 hard-blacklist in `LoopbackCapture` (`audio_win.rs`) and Layer 2 detection
/// in [`DefaultPlaybackGuard`].
pub fn is_vbcable_endpoint_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("vb-audio")
        || lower.contains("vbaudio")
        || lower.contains("vb-cable")
        || lower.contains("vbcable")
        || lower.contains("cable-a ")
        || lower.contains("cable-b ")
        || lower.contains("cable-c ")
        || lower.contains("cable-d ")
}

/// Returns `true` when a Windows device hardware ID or PnP instance ID matches VB-CABLE
/// (`VBAUDIOVACWDM` / VB-Audio virtual audio cable driver).
pub fn is_vbcable_hardware_id(hwid: &str) -> bool {
    let lower = hwid.to_ascii_lowercase();
    lower.contains("vbaudiovacwdm")
        || lower.contains("vbaudio")
        || lower.contains("vb-audio")
        || lower.contains("vbcable")
}

/// Combined endpoint check across friendly name, WASAPI endpoint ID, and optional hardware ID.
pub fn is_vbcable_endpoint(name: &str, device_id: &str, hardware_id: Option<&str>) -> bool {
    is_vbcable_endpoint_name(name)
        || is_vbcable_hardware_id(device_id)
        || hardware_id.is_some_and(is_vbcable_hardware_id)
}

#[cfg(windows)]
mod win_impl {
    use super::{is_vbcable_endpoint, is_vbcable_endpoint_name, is_vbcable_hardware_id};
    use crate::{HostError, Result};
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};
    use windows::core::{implement, GUID, HRESULT, IUnknown, Interface, PCWSTR};
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    use windows::Win32::System::Com::*;

    const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };

    const PKEY_DEVICE_DESC: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 2,
    };

    const DEVPKEY_DEVICE_INSTANCE_ID: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x78c34fc8_104a_4aca_9ea4_524d52996e57),
        pid: 256,
    };

    /// Undocumented Windows `PolicyConfigClient` CLSID (`870af99c-171d-4f9e-af0d-e63df40c2bc9`).
    const CLSID_POLICY_CONFIG_CLIENT: GUID =
        GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    /// Undocumented Windows `IPolicyConfig` IID (`f8679f50-850a-41cf-9c72-430f290290c8`).
    const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

    /// COM vtable layout for `IPolicyConfig` (Windows 7 through Windows 11 25H2).
    #[repr(C)]
    #[allow(dead_code)]
    struct IPolicyConfigVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        _get_mix_format: *const c_void,
        _get_device_format: *const c_void,
        _reset_device_format: *const c_void,
        _set_device_format: *const c_void,
        _get_processing_period: *const c_void,
        _set_processing_period: *const c_void,
        _get_share_mode: *const c_void,
        _set_share_mode: *const c_void,
        _get_property_value: *const c_void,
        _set_property_value: *const c_void,
        set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
        _set_endpoint_visibility: *const c_void,
    }

    pub(crate) fn read_device_prop_string(dev: &IMMDevice, key: &PROPERTYKEY) -> Option<String> {
        unsafe {
            let store = dev.OpenPropertyStore(STGM_READ).ok()?;
            let pv = store.GetValue(key).ok()?;
            let s = PropVariantToStringAlloc(&pv).ok().map(|p| {
                let out = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const c_void));
                out
            });
            drop(pv);
            s.filter(|v| !v.is_empty())
        }
    }

    pub(crate) fn device_id_string(dev: &IMMDevice) -> Option<String> {
        unsafe {
            let id_pw = dev.GetId().ok()?;
            let id = id_pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id_pw.0 as *const c_void));
            if id.is_empty() {
                None
            } else {
                Some(id)
            }
        }
    }

    /// Inspects an `IMMDevice`'s friendly name, description, ID, and PnP instance ID to determine
    /// whether it belongs to VB-CABLE (`CABLE Input` / `VBAUDIOVACWDM`).
    pub fn is_vbcable_mmdevice(dev: &IMMDevice) -> bool {
        let id = device_id_string(dev).unwrap_or_default();
        let name = read_device_prop_string(dev, &PKEY_DEVICE_FRIENDLY_NAME).unwrap_or_default();
        let desc = read_device_prop_string(dev, &PKEY_DEVICE_DESC).unwrap_or_default();
        let inst = read_device_prop_string(dev, &DEVPKEY_DEVICE_INSTANCE_ID);
        is_vbcable_endpoint(&name, &id, inst.as_deref())
            || is_vbcable_endpoint_name(&desc)
            || is_vbcable_hardware_id(&desc)
    }

    /// Restores `device_id` as the Windows default playback endpoint across Console, Multimedia,
    /// and Communications roles via `IPolicyConfig::SetDefaultEndpoint`.
    pub fn restore_default_playback_endpoint(device_id: &str) -> Result<()> {
        if device_id.is_empty() {
            return Err(HostError::Other("empty device_id for SetDefaultEndpoint".into()));
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let unk: IUnknown =
                CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
            let mut raw: *mut c_void = std::ptr::null_mut();
            let qhr = unk.query(&IID_IPOLICY_CONFIG as *const GUID, &mut raw);
            if qhr.is_err() || raw.is_null() {
                return Err(HostError::Os(format!(
                    "IPolicyConfig QueryInterface failed: {qhr:?}"
                )));
            }
            let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
            let vtbl = *(raw as *const *const IPolicyConfigVtbl);
            let mut last_err: Option<HRESULT> = None;
            for role in [eConsole, eMultimedia, eCommunications] {
                let hr = ((*vtbl).set_default_endpoint)(raw, PCWSTR(wide.as_ptr()), role);
                if hr.is_err() {
                    last_err = Some(hr);
                }
            }
            ((*vtbl).release)(raw);
            if let Some(hr) = last_err {
                return Err(HostError::Os(format!(
                    "IPolicyConfig::SetDefaultEndpoint failed: {hr:?}"
                )));
            }
        }
        Ok(())
    }

    fn find_first_real_render_device(enumerator: &IMMDeviceEnumerator) -> Option<String> {
        unsafe {
            if let Ok(def) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                if !is_vbcable_mmdevice(&def) {
                    if let Some(id) = device_id_string(&def) {
                        return Some(id);
                    }
                }
            }
            let col = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .ok()?;
            let count = col.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(dev) = col.Item(i) else { continue };
                if !is_vbcable_mmdevice(&dev) {
                    if let Some(id) = device_id_string(&dev) {
                        return Some(id);
                    }
                }
            }
            None
        }
    }

    #[implement(IMMNotificationClient)]
    struct PlaybackGuardNotifier {
        saved_real_id: Arc<Mutex<Option<String>>>,
    }

    impl IMMNotificationClient_Impl for PlaybackGuardNotifier_Impl {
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
            pwstrdefaultdeviceid: &PCWSTR,
        ) -> windows::core::Result<()> {
            if flow != eRender || (role != eConsole && role != eMultimedia) {
                return Ok(());
            }
            if pwstrdefaultdeviceid.is_null() {
                return Ok(());
            }
            let new_id = unsafe { pwstrdefaultdeviceid.to_string().unwrap_or_default() };
            if new_id.is_empty() {
                return Ok(());
            }
            let saved_slot = self.saved_real_id.clone();
            // Spawn a short-lived worker thread so we NEVER invoke MMDevice / IPolicyConfig
            // synchronously inside Windows' IMMNotificationClient callback.
            std::thread::spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
                    &MMDeviceEnumerator,
                    None,
                    CLSCTX_ALL,
                ) else {
                    return;
                };
                let wide: Vec<u16> = new_id.encode_utf16().chain(std::iter::once(0)).collect();
                let is_cable = match enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                    Ok(dev) => is_vbcable_mmdevice(&dev),
                    Err(_) => is_vbcable_hardware_id(&new_id),
                };
                if is_cable {
                    let restore_target = saved_slot
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .or_else(|| find_first_real_render_device(&enumerator));
                    if let Some(real_id) = restore_target {
                        if real_id != new_id {
                            match restore_default_playback_endpoint(&real_id) {
                                Ok(()) => crate::control::log(
                                    crate::control::Level::Info,
                                    "mic-guard: default playback switched to VB-CABLE; restored real speaker",
                                ),
                                Err(e) => crate::control::log(
                                    crate::control::Level::Warn,
                                    &format!("mic-guard: failed to restore real speaker ({e})"),
                                ),
                            }
                        }
                    }
                } else if let Ok(mut guard) = saved_slot.lock() {
                    *guard = Some(new_id);
                }
            });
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

    /// Guard that keeps the real (non-VB-CABLE) Windows Default Playback Device protected
    /// for its entire lifetime.
    pub struct DefaultPlaybackGuard {
        enumerator: IMMDeviceEnumerator,
        notifier: IMMNotificationClient,
        saved_real_id: Arc<Mutex<Option<String>>>,
    }

    // COM pointers created in MTA; dropped cleanly on teardown.
    unsafe impl Send for DefaultPlaybackGuard {}

    impl DefaultPlaybackGuard {
        pub fn new() -> Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let initial_real = find_first_real_render_device(&enumerator);
                // If default playback is ALREADY VB-CABLE at startup, immediately restore the real speaker.
                if let Ok(def) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                    if is_vbcable_mmdevice(&def) {
                        if let Some(ref real_id) = initial_real {
                            let _ = restore_default_playback_endpoint(real_id);
                        }
                    }
                }
                let saved_real_id = Arc::new(Mutex::new(initial_real));
                let notifier: IMMNotificationClient = PlaybackGuardNotifier {
                    saved_real_id: saved_real_id.clone(),
                }
                .into();
                enumerator.RegisterEndpointNotificationCallback(&notifier)?;
                Ok(Self {
                    enumerator,
                    notifier,
                    saved_real_id,
                })
            }
        }

        /// Returns the currently tracked real (non-VB-CABLE) default playback endpoint ID.
        pub fn saved_real_device_id(&self) -> Option<String> {
            self.saved_real_id.lock().ok().and_then(|g| g.clone())
        }
    }

    impl Drop for DefaultPlaybackGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .enumerator
                    .UnregisterEndpointNotificationCallback(&self.notifier);
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::{is_vbcable_mmdevice, restore_default_playback_endpoint, DefaultPlaybackGuard};
#[cfg(windows)]
pub(crate) use win_impl::{device_id_string, read_device_prop_string};

#[cfg(not(windows))]
pub struct DefaultPlaybackGuard {
    saved_real_id: Option<String>,
}

#[cfg(not(windows))]
impl DefaultPlaybackGuard {
    pub fn new() -> Result<Self> {
        Ok(Self {
            saved_real_id: None,
        })
    }

    pub fn saved_real_device_id(&self) -> Option<String> {
        self.saved_real_id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vbcable_name_blacklist_matches_cable_variants() {
        assert!(is_vbcable_endpoint_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_vbcable_endpoint_name("cable input"));
        assert!(is_vbcable_endpoint_name("CABLE Output (VB-Audio Virtual Cable)"));
        assert!(is_vbcable_endpoint_name("VB-Audio Point"));
        assert!(is_vbcable_endpoint_name("VB-Cable Virtual Device"));
        assert!(is_vbcable_endpoint_name("CABLE-A Input (VB-Audio Cable A)"));
    }

    #[test]
    fn vbcable_name_blacklist_allows_real_speakers() {
        assert!(!is_vbcable_endpoint_name("Speakers (Realtek(R) Audio)"));
        assert!(!is_vbcable_endpoint_name("Headphones (Sony WH-1000XM5)"));
        assert!(!is_vbcable_endpoint_name("LG ULTRAGEAR (AMD High Definition Audio Device)"));
        assert!(!is_vbcable_endpoint_name("USB Audio DAC"));
    }

    #[test]
    fn vbcable_hardware_id_check() {
        assert!(is_vbcable_hardware_id(r"ROOT\MEDIA\VBAUDIOVACWDM"));
        assert!(is_vbcable_hardware_id("vbaudiovacwdm"));
        assert!(!is_vbcable_hardware_id(r"HDAUDIO\FUNC_01&VEN_10EC&DEV_0295"));
        assert!(is_vbcable_endpoint(
            "Custom Renamed Device",
            "{0.0.0.00000000}.{1111}",
            Some(r"ROOT\MEDIA\VBAUDIOVACWDM"),
        ));
        assert!(!is_vbcable_endpoint(
            "Speakers (Realtek)",
            "{0.0.0.00000000}.{2222}",
            Some(r"HDAUDIO\FUNC_01&VEN_10EC"),
        ));
    }
}
