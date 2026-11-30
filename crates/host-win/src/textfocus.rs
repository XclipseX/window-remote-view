//! Text-input focus detection: tells the client when a text-editable control on the
//! captured display gains / loses keyboard focus so the Android side can pop up a keyboard.
//!
//! Detection (Windows): `IUIAutomation::GetFocusedElement` polled every 150 ms on a dedicated COM
//! STA thread (Edit / Document / editable `ValuePattern`, `IsPassword`), with a fallback to the
//! foreground thread's caret (`GetGUIThreadInfo`) when UIA fails (e.g. SYSTEM on the secure
//! desktop). The pure state machine ([`TextFocusTracker`], [`norm_rect`]) is unit-tested everywhere.

use std::time::{Duration, Instant};

use crate::cursor::CursorUpdate;
use crate::Rect;

/// Poll period of the detector.
pub const POLL_INTERVAL: Duration = Duration::from_millis(150);
/// "No text focus" must persist this long before `active=false` is sent (focus hops between controls).
pub const INACTIVE_DEBOUNCE: Duration = Duration::from_millis(250);
/// Rect changes smaller than this (normalised units, 0..=65535) are not re-sent.
pub const RECT_EPSILON: u16 = 400;

/// Poll period of the detached-keyboard detector.
pub const EXT_KEYBOARD_POLL: Duration = Duration::from_secs(3);

/// Classifies a raw-input keyboard device name (`RIDI_DEVICENAME`) as a detached keyboard.
/// Virtual (RDP / TeamViewer / `Root#`) and built-in (ACPI / i8042 / I2C-SPI HID) devices are not;
/// USB (`HID#VID_`) and Bluetooth (`BTHENUM`, `BTHLE`, `{00001124`) ones are.
pub fn is_external_keyboard_name(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    if n.contains("ROOT#") || n.contains("RDP_") || n.contains("TERMINPUT") || n.contains("TEAMVIEWER") || n.contains("VIRTUAL") {
        return false;
    }
    if n.contains("ACPI#") || n.contains("ACPI\\") || n.contains("*PNP0303") || n.contains("I8042") || n.contains("HID#ACPI") {
        return false;
    }
    n.contains("BTHENUM") || n.contains("BTHLE") || n.contains("{00001124") || n.contains("HID#VID_")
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
    while !stop() {
        if !ready() {
            tracker.reset();
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        // Detached keyboard: polled every 3 s and re-sent each time (1 byte) so that a client that
        // connects later learns it too; logged on change only.
        if ext_at.map_or(true, |t| t.elapsed() >= EXT_KEYBOARD_POLL) {
            ext_at = Some(Instant::now());
            let present = imp::external_keyboard_names().iter().any(|n| is_external_keyboard_name(n));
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
        let cur = det.detect(cap_rect());
        if let Some(u) = tracker.update(cur, Instant::now()) {
            if tx.send(u).is_err() {
                return;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Opens (`show`) or closes the Windows touch keyboard (TabTip, falling back to osk.exe).
pub fn set_windows_keyboard(show: bool) {
    imp::set_windows_keyboard(show);
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
        UIA_ValuePatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetGUIThreadInfo, PostMessageW, GUITHREADINFO, SC_CLOSE, WM_SYSCOMMAND,
    };

    /// Device names of all raw-input keyboards (`GetRawInputDeviceList` + `RIDI_DEVICENAME`).
    pub fn external_keyboard_names() -> Vec<String> {
        use windows::Win32::UI::Input::{
            GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RIDI_DEVICENAME, RIM_TYPEKEYBOARD,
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
                out.push(String::from_utf16_lossy(&buf[..end]));
            }
        }
        out
    }

    pub struct Detector {
        uia: Option<IUIAutomation>,
    }

    impl Detector {
        pub fn new() -> Self {
            // SYSTEM: attach to the input desktop BEFORE COM init. An STA creates a hidden window, and
            // a thread owning a window can never SetThreadDesktop again (ERROR_BUSY 0x800700AA,
            // which spammed the log every 250 ms). Later desktop changes are not followed here.
            let _ = crate::session_state::follow_input_desktop();
            // Dedicated STA thread: UIA wants a single-threaded apartment.
            let uia = unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
            };
            Self { uia }
        }

        pub fn detect(&mut self, cap: Rect) -> Option<TextFocus> {
            if let Some(f) = self.uia.as_ref().and_then(|u| uia_focus(u, cap)) {
                return f;
            }
            caret_focus(cap)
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
    }

    pub fn set_windows_keyboard(_show: bool) {}

    pub fn external_keyboard_names() -> Vec<String> {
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
