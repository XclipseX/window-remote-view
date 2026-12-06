//! Text-input focus detection: tells the client when a text-editable control on the
//! captured display gains / loses keyboard focus so the Android side can pop up a keyboard.
//!
//! Detection (Windows): `IUIAutomation::GetFocusedElement` polled every 250 ms (500 ms with a detached
//! keyboard attached) on a dedicated COM STA thread, paused while no client is streaming and replaced by
//! the cheap caret check while a fullscreen window (a game) is in the foreground (UIA clients make
//! Chromium/Electron/CEF apps switch to accessibility mode, which costs CPU) (Edit / Document / editable `ValuePattern`, `IsPassword`), with a fallback to the
//! foreground thread's caret (`GetGUIThreadInfo`) when UIA fails (e.g. SYSTEM on the secure
//! desktop). The pure state machine ([`TextFocusTracker`], [`norm_rect`]) is unit-tested everywhere.

use std::time::{Duration, Instant};

use crate::cursor::CursorUpdate;
use crate::Rect;

/// Poll period of the detector.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Poll period while the foreground window is fullscreen (game) or the client has a detached
/// keyboard (so the on-screen keyboard is not needed anyway).
pub const SLOW_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// "No text focus" must persist this long before `active=false` is sent (focus hops between controls).
pub const INACTIVE_DEBOUNCE: Duration = Duration::from_millis(250);
/// Rect changes smaller than this (normalised units, 0..=65535) are not re-sent.
pub const RECT_EPSILON: u16 = 400;

/// Poll period of the detached-keyboard detector.
pub const EXT_KEYBOARD_POLL: Duration = Duration::from_secs(3);

/// Classifies a raw-input keyboard device name (`RIDI_DEVICENAME`) as a detached keyboard.
/// Virtual (RDP / TeamViewer / `Root#`) and built-in (ACPI / i8042 / I2C-SPI HID) devices are not;
/// USB (`HID#VID_`, `USB#VID_`) and Bluetooth (`BTHENUM`, `BTHLE`, `BTHLEDevice`, classic HID
/// `{00001124`, HOGP `{00001812`) ones are.
pub fn is_external_keyboard_name(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    if n.contains("ROOT#") || n.contains("RDP_") || n.contains("TERMINPUT") || n.contains("TEAMVIEWER") || n.contains("VIRTUAL") {
        return false;
    }
    if n.contains("ACPI#") || n.contains("ACPI\\") || n.contains("*PNP0303") || n.contains("I8042") || n.contains("HID#ACPI") {
        return false;
    }
    n.contains("BTHENUM")
        || n.contains("BTHLE")
        || n.contains("{00001124")
        || n.contains("{00001812")
        || n.contains("HID#VID_")
        || n.contains("USB#VID_")
        || n.contains("HID#{0000") // BT HID-over-GATT/HID profile enumerated as HID#{uuid}_VID&...
        || (n.contains("VID_") && n.contains("PID_"))
}

/// One raw-input keyboard device (`GetRawInputDeviceList` + `RIDI_DEVICENAME` / `RIDI_DEVICEINFO`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbDevice {
    pub name: String,
    /// `dwNumberOfKeysTotal` (0 = unknown).
    pub keys: u32,
    pub subtype: u32,
    pub mode: u32,
}

/// Real keyboard (not a consumer-control / precision-touchpad collection that is reported as a keyboard):
/// `keys == 0` (unknown) is given the benefit of the doubt, otherwise needs a full key set.
pub fn is_external_keyboard(d: &KbDevice) -> bool {
    (d.keys == 0 || d.keys >= 60) && is_external_keyboard_name(&d.name)
}

/// Compact one-line description for the log.
fn describe_devices(devs: &[KbDevice]) -> String {
    if devs.is_empty() {
        return "(không có thiết bị bàn phím nào)".to_string();
    }
    devs.iter()
        .map(|d| {
            format!(
                "[{} keys={} sub={} mode={} => {}]",
                d.name,
                d.keys,
                d.subtype,
                d.mode,
                if is_external_keyboard(d) { "RỜI" } else { "nội bộ/ảo" }
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A focused text field, rectangle normalised over the captured display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextFocus {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub password: bool,
}

/// Normalises a pixel rect over `cap` (0..=65535), clipped to `cap`. `None` when empty or outside.
pub fn norm_rect(r: Rect, cap: Rect) -> Option<(u16, u16, u16, u16)> {
    let (cw, ch) = (cap.width(), cap.height());
    if cw <= 0 || ch <= 0 {
        return None;
    }
    let (l, t) = (r.left.max(cap.left), r.top.max(cap.top));
    let (rr, b) = (r.right.min(cap.right), r.bottom.min(cap.bottom));
    if rr <= l || b <= t {
        return None;
    }
    let n = |v: i32, origin: i32, size: i32| -> u16 {
        (((i64::from(v - origin)) * 65535) / i64::from(size)).clamp(0, 65535) as u16
    };
    let (x, y) = (n(l, cap.left, cw), n(t, cap.top, ch));
    let (x2, y2) = (n(rr, cap.left, cw), n(b, cap.top, ch));
    Some((x, y, x2.saturating_sub(x), y2.saturating_sub(y)))
}

/// Emits [`CursorUpdate::TextFocus`] on change only, with an off-debounce.
#[derive(Debug, Default)]
pub struct TextFocusTracker {
    /// `None` = nothing sent yet to the current client; `Some(None)` = inactive sent.
    sent: Option<Option<TextFocus>>,
    off_since: Option<Instant>,
}

impl TextFocusTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget what was sent (a new client connected): the next active focus is re-sent.
    pub fn reset(&mut self) {
        self.sent = None;
        self.off_since = None;
    }

    fn active_msg(f: TextFocus) -> CursorUpdate {
        CursorUpdate::TextFocus { active: true, x: f.x, y: f.y, w: f.w, h: f.h, password: f.password }
    }

    pub fn update(&mut self, cur: Option<TextFocus>, now: Instant) -> Option<CursorUpdate> {
        match cur {
            Some(f) => {
                self.off_since = None;
                if let Some(Some(old)) = self.sent {
                    let d = |a: u16, b: u16| a.abs_diff(b) > RECT_EPSILON;
                    if old.password == f.password && !d(old.x, f.x) && !d(old.y, f.y) && !d(old.w, f.w) && !d(old.h, f.h) {
                        return None;
                    }
                }
                self.sent = Some(Some(f));
                Some(Self::active_msg(f))
            }
            None => {
                if !matches!(self.sent, Some(Some(_))) {
                    return None;
                }
                let since = *self.off_since.get_or_insert(now);
                if now.saturating_duration_since(since) < INACTIVE_DEBOUNCE {
                    return None;
                }
                self.sent = Some(None);
                self.off_since = None;
                Some(CursorUpdate::TextFocus { active: false, x: 0, y: 0, w: 0, h: 0, password: false })
            }
        }
    }
}

/// Runs the detector until `stop()` is true; sends changes on `tx`. Blocks (call from its own thread).
pub fn run(
    stop: impl Fn() -> bool,
    ready: impl Fn() -> bool,
    cap_rect: impl Fn() -> Rect,
    tx: std::sync::mpsc::Sender<CursorUpdate>,
) {
    let mut tracker = TextFocusTracker::new();
    let mut det = imp::Detector::new();
    let mut ext_last: Option<bool> = None;
    let mut ext_at: Option<Instant> = None;
    let mut ext_devs: Option<Vec<KbDevice>> = None;
    while !stop() {
        if !ready() {
            tracker.reset();
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        // Detached keyboard: polled every 3 s and re-sent each time (1 byte) so that a client that
        // connects later learns it too; logged on change only.
        if ext_at.is_none_or(|t| t.elapsed() >= EXT_KEYBOARD_POLL) {
            ext_at = Some(Instant::now());
            let devs = imp::keyboard_devices();
            let present = devs.iter().any(is_external_keyboard);
            // Log every enumerated keyboard once at startup and whenever the device set changes.
            if ext_devs.as_ref() != Some(&devs) {
                crate::control::log(
                    crate::control::Level::Info,
                    &format!("input: bàn phím phát hiện {} thiết bị: {}", devs.len(), describe_devices(&devs)),
                );
                ext_devs = Some(devs);
            }
            if ext_last != Some(present) {
                crate::control::log(
                    crate::control::Level::Info,
                    &format!("input: bàn phím rời {}", if present { "đã gắn (client không tự bật bàn phím ảo)" } else { "không có / đã rút" }),
                );
                ext_last = Some(present);
            }
            if tx.send(CursorUpdate::ExternalKeyboard { present }).is_err() {
                return;
            }
        }
        // A fullscreen foreground window (game, F11 video) must not be probed through UIA: use the
        // cheap caret check (no cross-process automation calls) and a slower cadence.
        let fullscreen = crate::winperf::foreground_is_fullscreen();
        let cur = if fullscreen { det.detect_light(cap_rect()) } else { det.detect(cap_rect()) };
        if let Some(u) = tracker.update(cur, Instant::now()) {
            if tx.send(u).is_err() {
                return;
            }
        }
        std::thread::sleep(if fullscreen || ext_last == Some(true) { SLOW_POLL_INTERVAL } else { POLL_INTERVAL });
    }
}

/// Opens (`show`) or closes the Windows touch keyboard (TabTip, falling back to osk.exe).
pub fn set_windows_keyboard(show: bool) {
    imp::set_windows_keyboard(show);
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::thread::JoinHandle;
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
        UIA_ValuePatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, FindWindowW, GetGUIThreadInfo, PeekMessageW, PostMessageW,
        TranslateMessage, GUITHREADINFO, MSG, PM_REMOVE, SC_CLOSE, WM_SYSCOMMAND,
    };

    /// All raw-input keyboards (`GetRawInputDeviceList`, `RIDI_DEVICENAME`, `RIDI_DEVICEINFO`).
    pub fn keyboard_devices() -> Vec<KbDevice> {
        use windows::Win32::UI::Input::{
            GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RIDI_DEVICEINFO, RIDI_DEVICENAME, RID_DEVICE_INFO,
            RIM_TYPEKEYBOARD,
        };
        let mut out = Vec::new();
        unsafe {
            let sz = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
            let mut n = 0u32;
            if GetRawInputDeviceList(None, &mut n, sz) == u32::MAX || n == 0 {
                return out;
            }
            let mut list = vec![RAWINPUTDEVICELIST::default(); n as usize];
            let got = GetRawInputDeviceList(Some(list.as_mut_ptr()), &mut n, sz);
            if got == u32::MAX {
                return out;
            }
            for d in list.iter().take(got as usize) {
                if d.dwType != RIM_TYPEKEYBOARD {
                    continue;
                }
                let mut len = 0u32;
                if GetRawInputDeviceInfoW(Some(d.hDevice), RIDI_DEVICENAME, None, &mut len) == u32::MAX || len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize];
                let r = GetRawInputDeviceInfoW(
                    Some(d.hDevice),
                    RIDI_DEVICENAME,
                    Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut len,
                );
                if r == u32::MAX {
                    continue;
                }
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                let name = String::from_utf16_lossy(&buf[..end]);

                let mut info = RID_DEVICE_INFO::default();
                info.cbSize = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
                let mut isz = info.cbSize;
                let (mut keys, mut subtype, mut mode) = (0u32, 0u32, 0u32);
                if GetRawInputDeviceInfoW(
                    Some(d.hDevice),
                    RIDI_DEVICEINFO,
                    Some(&mut info as *mut RID_DEVICE_INFO as *mut core::ffi::c_void),
                    &mut isz,
                ) != u32::MAX
                {
                    let k = info.Anonymous.keyboard;
                    keys = k.dwNumberOfKeysTotal;
                    subtype = k.dwSubType;
                    mode = k.dwKeyboardMode;
                }
                out.push(KbDevice { name, keys, subtype, mode });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    const DESKTOP_CHECK_EVERY: Duration = Duration::from_millis(500);

    struct StaWorker {
        tx: SyncSender<(Rect, SyncSender<Option<TextFocus>>)>,
        join: Option<JoinHandle<()>>,
    }

    impl StaWorker {
        /// Spawns a clean COM STA thread that attaches to the current input desktop ONCE
        /// *before* calling `CoInitializeEx(COINIT_APARTMENTTHREADED)`, and NEVER calls
        /// `SetThreadDesktop` afterward (avoiding `ERROR_BUSY` / `0x800700AA`).
        fn spawn(is_system: bool) -> Option<Self> {
            let (tx, rx) = sync_channel::<(Rect, SyncSender<Option<TextFocus>>)>(2);
            let join = std::thread::Builder::new()
                .name("rv-textfocus-sta".into())
                .spawn(move || {
                    crate::winperf::eco_qos_this_thread("textfocus-sta");
                    if is_system {
                        let _ = crate::session_state::follow_input_desktop();
                    }
                    // SAFETY: STA COM lifecycle owned strictly by this dedicated thread.
                    let (uia, com_init) = unsafe {
                        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                        let com_init = hr.is_ok();
                        let uia = CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                        (uia, com_init)
                    };
                    loop {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok((cap, reply)) => {
                                unsafe {
                                    let mut msg = MSG::default();
                                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                                        let _ = TranslateMessage(&msg);
                                        DispatchMessageW(&msg);
                                    }
                                }
                                let res = uia
                                    .as_ref()
                                    .and_then(|u| uia_focus(u, cap))
                                    .unwrap_or_else(|| caret_focus(cap));
                                let _ = reply.send(res);
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                unsafe {
                                    let mut msg = MSG::default();
                                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                                        let _ = TranslateMessage(&msg);
                                        DispatchMessageW(&msg);
                                    }
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    drop(uia);
                    if com_init {
                        // SAFETY: matched with successful CoInitializeEx on this thread.
                        unsafe { CoUninitialize() };
                    }
                })
                .ok()?;
            Some(Self { tx, join: Some(join) })
        }

        fn detect(&self, cap: Rect) -> Option<Option<TextFocus>> {
            let (rtx, rrx) = sync_channel(1);
            self.tx.send((cap, rtx)).ok()?;
            rrx.recv_timeout(Duration::from_millis(400)).ok()
        }
    }

    impl StaWorker {
        fn shutdown(mut self) {
            let join = self.join.take();
            drop(self.tx);
            if let Some(j) = join {
                let _ = j.join();
            }
        }
    }

    pub struct Detector {
        is_system: bool,
        current_desktop: Option<String>,
        last_desktop_check: Option<Instant>,
        worker: Option<StaWorker>,
    }

    impl Detector {
        pub fn new() -> Self {
            let is_system = crate::session_state::running_as_system();
            let current_desktop = if is_system {
                crate::session_state::get_input_desktop_name()
            } else {
                None
            };
            let worker = StaWorker::spawn(is_system);
            Self {
                is_system,
                current_desktop,
                last_desktop_check: Some(Instant::now()),
                worker,
            }
        }

        fn respawn_worker(&mut self) {
            if let Some(w) = self.worker.take() {
                w.shutdown();
            }
            self.worker = StaWorker::spawn(self.is_system);
        }

        /// Caret-only detection (`GetGUIThreadInfo`): no UIA, safe to call while a game is foreground.
        pub fn detect_light(&mut self, cap: Rect) -> Option<TextFocus> {
            caret_focus(cap)
        }

        pub fn detect(&mut self, cap: Rect) -> Option<TextFocus> {
            // Read-only desktop name check (OpenInputDesktop(READ) + CloseDesktop, NO SetThreadDesktop).
            // Only respawn the COM STA child thread when the desktop name genuinely changes.
            if self.is_system
                && self
                    .last_desktop_check
                    .is_none_or(|t| t.elapsed() >= DESKTOP_CHECK_EVERY)
            {
                self.last_desktop_check = Some(Instant::now());
                if let Some(name) = crate::session_state::get_input_desktop_name() {
                    if self.current_desktop.as_deref() != Some(name.as_str()) {
                        self.current_desktop = Some(name);
                        self.respawn_worker();
                    }
                }
            }
            if let Some(w) = self.worker.as_ref() {
                if let Some(res) = w.detect(cap) {
                    return res;
                }
                // Worker exited or timed out: respawn once for the next poll.
                self.respawn_worker();
            }
            None
        }
    }

    impl Drop for Detector {
        fn drop(&mut self) {
            if let Some(w) = self.worker.take() {
                w.shutdown();
            }
        }
    }

    /// `Some(result)` when UIA could answer (result `None` = focused element is not editable),
    /// `None` when UIA failed (fall back to the caret).
    fn uia_focus(uia: &IUIAutomation, cap: Rect) -> Option<Option<TextFocus>> {
        unsafe {
            let el = uia.GetFocusedElement().ok()?;
            if !el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true) {
                return Some(None);
            }
            let ct = el.CurrentControlType().ok()?;
            let password = el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false);
            let value_ro = el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .ok()
                .and_then(|p| p.CurrentIsReadOnly().ok())
                .map(|b| b.as_bool());
            let editable = if ct == UIA_EditControlTypeId {
                value_ro != Some(true)
            } else if ct == UIA_DocumentControlTypeId {
                value_ro == Some(false) // read-only pages / viewers must not pop the keyboard
            } else if ct == UIA_ComboBoxControlTypeId {
                // editable combo boxes expose a writable ValuePattern
                value_ro == Some(false) && el.CurrentIsKeyboardFocusable().map(|b| b.as_bool()).unwrap_or(false)
            } else {
                false
            };
            if !editable && !password {
                return Some(None);
            }
            let r = el.CurrentBoundingRectangle().ok()?;
            let rect = Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
            Some(norm_rect(rect, cap).map(|(x, y, w, h)| TextFocus { x, y, w, h, password }))
        }
    }

    fn caret_focus(cap: Rect) -> Option<TextFocus> {
        unsafe {
            let mut gi = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            GetGUIThreadInfo(0, &mut gi).ok()?;
            if gi.hwndCaret.is_invalid() {
                return None;
            }
            let RECT { left, top, right, bottom } = gi.rcCaret;
            let mut tl = POINT { x: left, y: top };
            let mut br = POINT { x: right.max(left + 2), y: bottom.max(top + 2) };
            if !ClientToScreen(gi.hwndCaret, &mut tl).as_bool() || !ClientToScreen(gi.hwndCaret, &mut br).as_bool() {
                return None;
            }
            let rect = Rect { left: tl.x, top: tl.y, right: br.x, bottom: br.y };
            norm_rect(rect, cap).map(|(x, y, w, h)| TextFocus { x, y, w, h, password: false })
        }
    }

    pub fn set_windows_keyboard(show: bool) {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x0800_0000;
        if crate::session_state::desktop_locked() {
            crate::control::log(
                crate::control::Level::Info,
                &format!("keyboard: skip TabTip/OSK on secure desktop (show={show})"),
            );
            return;
        }
        if show {
            let base = std::env::var("CommonProgramFiles").unwrap_or_else(|_| r"C:\Program Files\Common Files".into());
            let tabtip = std::path::Path::new(&base).join(r"microsoft shared\ink\TabTip.exe");
            let ok = std::process::Command::new(&tabtip).spawn().is_ok();
            if !ok {
                let _ = std::process::Command::new("osk.exe").spawn();
            }
        } else {
            unsafe {
                if let Ok(h) = FindWindowW(w!("IPTip_Main_Window"), None) {
                    let _ = PostMessageW(Some(h), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
                }
            }
            let _ = std::process::Command::new("taskkill")
                .args(["/IM", "osk.exe", "/F"])
                .creation_flags(NO_WINDOW)
                .status();
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub struct Detector;

    impl Detector {
        pub fn new() -> Self {
            Self
        }
        pub fn detect(&mut self, _cap: Rect) -> Option<TextFocus> {
            None
        }
        pub fn detect_light(&mut self, _cap: Rect) -> Option<TextFocus> {
            None
        }
    }

    pub fn set_windows_keyboard(_show: bool) {}

    pub fn keyboard_devices() -> Vec<KbDevice> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(x: u16) -> TextFocus {
        TextFocus { x, y: 100, w: 5000, h: 800, password: false }
    }

    #[test]
    fn external_keyboard_classification() {
        assert!(is_external_keyboard_name(r"\\?\HID#VID_046D&PID_C52B&MI_00#7&2a#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}"));
        assert!(is_external_keyboard_name(r"\\?\HID#{00001124-0000-1000-8000-00805f9b34fb}_VID&0002046d_PID&b35b#8&1"));
        assert!(is_external_keyboard_name(r"\\?\BTHENUM#{00001124-0000-1000-8000-00805f9b34fb}_LOCALMFG&000f#7"));
        assert!(!is_external_keyboard_name(r"\\?\ACPI#ASU1208#4&2a#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}"));
        assert!(!is_external_keyboard_name(r"\\?\ACPI#PNP0303#4&1b#{884b96c3-56ef-11d1-bc8c-00a0c91405dd}"));
        assert!(!is_external_keyboard_name(r"\\?\HID#ACPI&VEN_ASUE&DEV_1208#5&1#{884b}"));
        assert!(!is_external_keyboard_name(r"\\?\ROOT#RDP_KBD#0000#{884b96c3}"));
        assert!(!is_external_keyboard_name(r"\\?\HID#VID_046D&PID_C52B#TeamViewer_virtual"));
        assert!(is_external_keyboard_name(r"\\?\USB#VID_04D9&PID_0169#6&1#{884b96c3}"));
        assert!(is_external_keyboard_name(r"\\?\HID#{00001812-0000-1000-8000-00805f9b34fb}_DEV_VID&02046d_PID&b35b#9&1"));
        let kb = |name: &str, keys| KbDevice { name: name.to_string(), keys, subtype: 0, mode: 0 };
        assert!(is_external_keyboard(&kb(r"\\?\HID#VID_046D&PID_C52B&MI_00#7&2a", 104)));
        assert!(is_external_keyboard(&kb(r"\\?\HID#VID_046D&PID_C52B&MI_00#7&2a", 0)));
        assert!(!is_external_keyboard(&kb(r"\\?\HID#VID_046D&PID_C52B&MI_01#7&2a", 12)));
    }

    #[test]
    fn norm_rect_clips_and_scales() {
        let cap = Rect { left: 1000, top: 0, right: 3000, bottom: 1000 };
        let (x, y, w, h) = norm_rect(Rect { left: 1000, top: 0, right: 2000, bottom: 500 }, cap).unwrap();
        assert_eq!((x, y), (0, 0));
        assert!((i32::from(w) - 32767).abs() <= 2 && (i32::from(h) - 32767).abs() <= 2);
        // partially outside: clipped to the display
        let (x, _, w, _) = norm_rect(Rect { left: 0, top: 0, right: 2000, bottom: 10 }, cap).unwrap();
        assert_eq!(x, 0);
        assert!((i32::from(w) - 32767).abs() <= 2);
        // fully outside / empty
        assert!(norm_rect(Rect { left: 0, top: 0, right: 900, bottom: 10 }, cap).is_none());
        assert!(norm_rect(Rect { left: 1500, top: 5, right: 1500, bottom: 9 }, cap).is_none());
        assert!(norm_rect(Rect { left: 0, top: 0, right: 5, bottom: 5 }, Rect::default()).is_none());
    }

    #[test]
    fn tracker_sends_on_change_only_with_off_debounce() {
        let t0 = Instant::now();
        let mut t = TextFocusTracker::new();
        assert!(t.update(None, t0).is_none());
        assert!(matches!(t.update(Some(f(10)), t0), Some(CursorUpdate::TextFocus { active: true, x: 10, .. })));
        assert!(t.update(Some(f(10)), t0).is_none());
        assert!(t.update(Some(f(200)), t0).is_none(), "tiny move ignored");
        assert!(t.update(Some(f(5000)), t0).is_some(), "big move re-sent");
        let pw = TextFocus { password: true, ..f(5000) };
        assert!(t.update(Some(pw), t0).is_some(), "password flag change re-sent");
        // blip off then on within debounce: nothing sent
        assert!(t.update(None, t0).is_none());
        assert!(t.update(Some(pw), t0 + Duration::from_millis(100)).is_none());
        // off long enough
        assert!(t.update(None, t0 + Duration::from_millis(200)).is_none());
        let off = t.update(None, t0 + Duration::from_millis(200) + INACTIVE_DEBOUNCE);
        assert!(matches!(off, Some(CursorUpdate::TextFocus { active: false, .. })));
        assert!(t.update(None, t0 + Duration::from_secs(5)).is_none());
        // reset re-sends the same focus
        t.reset();
        assert!(t.update(Some(pw), t0).is_some());
    }
}
