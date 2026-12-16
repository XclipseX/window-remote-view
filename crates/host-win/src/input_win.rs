//! Windows input injection.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::os::windows::io::FromRawHandle;
use std::time::{Duration, Instant};

use rv_proto::{phase, InputEvent, TouchPoint};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetHandleInformation, E_ACCESSDENIED, ERROR_NOT_ALL_ASSIGNED,
    HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, LUID, POINT,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, LookupPrivilegeValueW, SecurityImpersonation,
    SetTokenInformation, TokenPrimary, TokenSessionId, TokenUIAccess, LUID_AND_ATTRIBUTES,
    SECURITY_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_ADJUST_SESSIONID, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, ResumeThread, TerminateProcess,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::Pointer::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::input::{
    norm_to_px, px_to_virtual_norm, HelperMsg, InputInjector, HELPER_REPLY_ERR, HELPER_REPLY_OK,
    HELPER_REPLY_READY, INPUT_HELPER_FLAG,
};
use crate::{HostError, Rect, Result};

const MAX_CONTACTS: u32 = 10;
/// A contact is injected at most once per this interval (~330 Hz): a 240 Hz panel plus per-finger
/// packets must not turn into thousands of `WM_POINTER*` messages per second for every app.
const MIN_MOVE_INTERVAL: Duration = Duration::from_millis(3);
/// While a touch/pen contact is held, the `rv-input` thread re-injects it (UPDATE at the last
/// position) when no other frame arrived for this long. Android sends nothing while a finger is
/// perfectly still, and Windows' gesture recogniser (press-and-hold -> right-click, long-press in
/// apps, drag-after-hold) needs a continuous stream of pointer updates, otherwise the contact
/// may look stale / is never promoted to a hold.
const HOLD_HEARTBEAT: Duration = Duration::from_millis(16);
/// Mouse-fallback only: a finger held this long without moving becomes a right click.
const FALLBACK_LONG_PRESS: Duration = Duration::from_millis(500);
/// Mouse-fallback long-press tolerance in pixels.
const FALLBACK_LONG_PRESS_SLOP_PX: i32 = 10;
/// After repeated `InjectSyntheticPointerInput` failures, wait this long before trying to create
/// a new synthetic device (no create/destroy storm).
const DEVICE_RETRY_BACKOFF: Duration = Duration::from_secs(5);
/// Backoff before retrying to spawn the user-token UIAccess helper after a spawn failure.
const HELPER_RETRY_BACKOFF: Duration = Duration::from_secs(5);

struct RawInjector {
    display: Rect,
    touch_dev: Option<HSYNTHETICPOINTERDEVICE>,
    pen_dev: Option<HSYNTHETICPOINTERDEVICE>,
    /// Active touch contacts: id -> last pixel position.
    contacts: BTreeMap<u8, (i32, i32)>,
    pen_down: bool,
    /// Last pen pressure/tilt/buttons, replayed by the hold heartbeat.
    pen_last: (u16, i8, i8, u8),
    pen_last_inject: Option<Instant>,
    /// A heartbeat line was already logged for the current hold (reset when nothing is held).
    hb_logged: bool,
    /// Mouse-fallback finger: (start time, start normalised pos, 0 pending / 1 right-click fired / 2 moved too far).
    fallback_hold: Option<(Instant, (u16, u16), u8)>,
    /// Active finger id when touch falls back to mouse events via `SendInput`.
    fallback_touch_id: Option<u8>,
    /// Last injection time per touch contact (move rate cap).
    last_touch_inject: BTreeMap<u8, Instant>,
    /// Consecutive `InjectSyntheticPointerInput(touch)` failures.
    touch_fail: u32,
    /// Do not (re)create the touch device before this instant.
    touch_retry_at: Option<Instant>,
    /// Last pen pixel position (to lift the pen on release).
    pen_pos: (i32, i32),
    /// Rate limit for touch diagnostics (last log time, suppressed count).
    touch_log_at: Option<Instant>,
    touch_log_suppressed: u32,
    /// Keys currently held down on the host (scancode, extended). A lost key-up (client gone,
    /// desktop switch) would leave e.g. Ctrl/Win stuck so that typing turns into shortcuts;
    /// they are lifted in [`release_all`](Self::release_all).
    held_keys: std::collections::BTreeSet<(u16, bool)>,
    /// Rate limit for key diagnostics (last log time, suppressed count).
    key_log_at: Option<Instant>,
    key_log_suppressed: u32,
    /// Set when `InjectSyntheticPointerInput` returns `E_ACCESSDENIED` (`0x80070005`) or
    /// `SendInput` returns `0` (blocked by UIPI / Windows 11 LocalSystem isolation on `Default`).
    access_denied_detected: bool,
    /// True when injecting on Winlogon / secure desktop: converts text to scancodes and logs diagnostics.
    on_secure_desktop: bool,
    /// The secure-desktop text->scancode path was logged once (never per keystroke: no password length in logs).
    secure_text_logged: bool,
}

// The synthetic device handles are plain handles, used from one thread.
unsafe impl Send for RawInjector {}

fn create_pointer_devices() -> (Option<HSYNTHETICPOINTERDEVICE>, Option<HSYNTHETICPOINTERDEVICE>) {
    unsafe {
        let touch_dev = match CreateSyntheticPointerDevice(PT_TOUCH, MAX_CONTACTS, POINTER_FEEDBACK_DEFAULT) {
            Ok(d) => Some(d),
            Err(e) => {
                crate::control::log(
                    crate::control::Level::Warn,
                    &format!("input: CreateSyntheticPointerDevice(PT_TOUCH) failed: {e}; touch will fall back to mouse"),
                );
                None
            }
        };
        let pen_dev = match CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT) {
            Ok(d) => Some(d),
            Err(e) => {
                crate::control::log(
                    crate::control::Level::Warn,
                    &format!("input: CreateSyntheticPointerDevice(PT_PEN) failed: {e}; pen disabled on this desktop"),
                );
                None
            }
        };
        (touch_dev, pen_dev)
    }
}

fn create_touch_device_only() -> Option<HSYNTHETICPOINTERDEVICE> {
    // SAFETY: plain Win32 call returning an owned device handle.
    unsafe { CreateSyntheticPointerDevice(PT_TOUCH, MAX_CONTACTS, POINTER_FEEDBACK_DEFAULT) }.ok()
}

impl RawInjector {
    /// `display` is the desktop rect of the captured (virtual) display.
    /// Synthetic touch/pen device failures are logged and degraded gracefully so
    /// mouse, keyboard, and `SendSAS` always remain available (including on Winlogon).
    fn new(display: Rect, create_pointer: bool) -> Result<Self> {
        let (touch_dev, pen_dev) = if create_pointer {
            create_pointer_devices()
        } else {
            (None, None)
        };
        Ok(Self {
            display,
            touch_dev,
            pen_dev,
            contacts: BTreeMap::new(),
            pen_down: false,
            pen_last: (0, 0, 0, 0),
            pen_last_inject: None,
            hb_logged: false,
            fallback_hold: None,
            fallback_touch_id: None,
            last_touch_inject: BTreeMap::new(),
            touch_fail: 0,
            touch_retry_at: None,
            pen_pos: (0, 0),
            touch_log_at: None,
            touch_log_suppressed: 0,
            held_keys: std::collections::BTreeSet::new(),
            key_log_at: None,
            key_log_suppressed: 0,
            access_denied_detected: false,
            on_secure_desktop: !create_pointer,
            secure_text_logged: false,
        })
    }

    fn set_secure_desktop(&mut self, secure: bool) {
        if secure != self.on_secure_desktop {
            self.secure_text_logged = false;
        }
        self.on_secure_desktop = secure;
    }

    fn take_access_denied(&mut self) -> bool {
        std::mem::take(&mut self.access_denied_detected)
    }

    /// Lifts every contact that is still "down" (touch, pen, mouse-fallback finger) so Windows never
    /// believes a finger is held after the client left / the desktop changed / the app closed.
    /// Errors are ignored: the device may already belong to a gone desktop.
    fn release_all_raw(&mut self) {
        if !self.contacts.is_empty() || self.pen_down || self.fallback_touch_id.is_some() {
            crate::control::log(
                crate::control::Level::Info,
                &format!(
                    "input: releasing held contacts (touch={}, pen={}, mouse-fallback={}) - cause: release_all (client left / pause / desktop change)",
                    self.contacts.len(),
                    self.pen_down,
                    self.fallback_touch_id.is_some()
                ),
            );
        }
        self.hb_logged = false;
        self.fallback_hold = None;
        if let Some(dev) = self.touch_dev {
            if !self.contacts.is_empty() {
                let infos: Vec<POINTER_TYPE_INFO> = self
                    .contacts
                    .iter()
                    .take(MAX_CONTACTS as usize)
                    .map(|(id, (x, y))| touch_info(*id, POINTER_FLAG_UP, *x, *y, 0))
                    .collect();
                // SAFETY: valid device handle + initialised POINTER_TYPE_INFO array.
                let _ = unsafe { InjectSyntheticPointerInput(dev, &infos) };
            }
        }
        self.contacts.clear();
        self.last_touch_inject.clear();
        if self.pen_down {
            if let Some(dev) = self.pen_dev {
                let (x, y) = self.pen_pos;
                let mut pen = POINTER_PEN_INFO::default();
                pen.pointerInfo = POINTER_INFO {
                    pointerType: PT_PEN,
                    pointerId: 0,
                    pointerFlags: POINTER_FLAG_UP,
                    ptPixelLocation: POINT { x, y },
                    ..Default::default()
                };
                let info = POINTER_TYPE_INFO { r#type: PT_PEN, Anonymous: POINTER_TYPE_INFO_0 { penInfo: pen } };
                // SAFETY: as above.
                let _ = unsafe { InjectSyntheticPointerInput(dev, &[info]) };
            }
            self.pen_down = false;
        }
        if self.fallback_touch_id.take().is_some() {
            let inp = self.mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
            let _ = self.send_inputs(&[inp]);
        }
        // Lift keys still held (stuck Ctrl/Alt/Win/Shift would turn typing into shortcuts).
        let held = std::mem::take(&mut self.held_keys);
        for (sc, ext) in held {
            let mut f = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
            if ext {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            let inp = self.key(0, sc, f);
            let _ = self.send_inputs(&[inp]);
        }
    }

    /// Warn-level key diagnostic ("input: key: ..."), at most one line per 2 s.
    fn key_warn(&mut self, msg: &str) {
        let now = Instant::now();
        if self.key_log_at.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2)) {
            self.key_log_suppressed += 1;
            return;
        }
        self.key_log_at = Some(now);
        let n = std::mem::take(&mut self.key_log_suppressed);
        crate::control::log(crate::control::Level::Warn, &format!("input: key: {msg} (+{n} suppressed)"));
    }

    /// Warn-level touch diagnostic, at most one line per 2 s (suppressed count is appended).
    fn touch_warn(&mut self, msg: &str) {
        let now = Instant::now();
        if self.touch_log_at.is_some_and(|t| now.duration_since(t) < Duration::from_secs(2)) {
            self.touch_log_suppressed += 1;
            return;
        }
        self.touch_log_at = Some(now);
        let n = std::mem::take(&mut self.touch_log_suppressed);
        crate::control::log(crate::control::Level::Warn, &format!("input: touch: {msg} (+{n} suppressed)"));
    }

    /// Creates the touch device again after a failure streak, at most every [`DEVICE_RETRY_BACKOFF`].
    fn maybe_recreate_touch_dev(&mut self) {
        if self.touch_dev.is_some() || self.fallback_touch_id.is_some() {
            return;
        }
        let Some(at) = self.touch_retry_at else { return };
        if Instant::now() < at {
            return;
        }
        self.touch_retry_at = None;
        let t = create_touch_device_only();
        if t.is_some() {
            self.touch_fail = 0;
            crate::control::log(crate::control::Level::Info, "input: synthetic touch device re-created");
        } else {
            self.touch_retry_at = Some(Instant::now() + DEVICE_RETRY_BACKOFF);
        }
        self.touch_dev = t;
    }

    /// Follows the live desktop rect of the captured output (resolution / position changes).
    pub fn set_display(&mut self, display: Rect) {
        self.display = display;
    }

    fn destroy_devices(&mut self) {
        self.release_all_raw();
        self.touch_fail = 0;
        self.touch_retry_at = None;
        self.access_denied_detected = false;
        unsafe {
            if let Some(d) = self.touch_dev.take() {
                DestroySyntheticPointerDevice(d);
            }
            if let Some(d) = self.pen_dev.take() {
                DestroySyntheticPointerDevice(d);
            }
        }
        self.contacts.clear();
        self.pen_down = false;
        self.fallback_touch_id = None;
    }

    fn recreate_devices(&mut self) {
        let (touch_dev, pen_dev) = create_pointer_devices();
        self.touch_dev = touch_dev;
        self.pen_dev = pen_dev;
    }

    fn map(&self, x: u16, y: u16) -> (i32, i32) {
        (
            norm_to_px(x, self.display.left, self.display.width()),
            norm_to_px(y, self.display.top, self.display.height()),
        )
    }

    fn send_inputs(&mut self, inputs: &[INPUT]) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if n as usize != inputs.len() {
            if n == 0 {
                self.access_denied_detected = true;
            }
            return Err(HostError::Os(format!("SendInput injected {n}/{}", inputs.len())));
        }
        Ok(())
    }

    fn mouse(&self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn mouse_abs(&self, x: u16, y: u16, extra: MOUSE_EVENT_FLAGS) -> INPUT {
        let (px, py) = self.map(x, y);
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        self.mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | extra,
            px_to_virtual_norm(px, vx, vw),
            px_to_virtual_norm(py, vy, vh),
            0,
        )
    }

    fn key(&self, vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    /// Graceful single-finger touch -> mouse fallback via `SendInput` for desktops
    /// where synthetic pointer injection is unavailable (e.g. Winlogon lock/PIN screen).
    fn inject_touch_as_mouse(&mut self, points: &[TouchPoint]) -> Result<()> {
        let chosen = match self.fallback_touch_id {
            Some(active_id) => points.iter().find(|p| p.id == active_id),
            None => points.iter().find(|p| p.phase == phase::DOWN).or_else(|| points.first()),
        };
        let Some(p) = chosen else {
            return Ok(());
        };
        match p.phase {
            phase::DOWN => {
                self.fallback_touch_id = Some(p.id);
                self.fallback_hold = Some((Instant::now(), (p.x, p.y), 0u8));
                let move_in = self.mouse_abs(p.x, p.y, MOUSE_EVENT_FLAGS(0));
                let down_in = self.mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0);
                self.send_inputs(&[move_in, down_in])
            }
            phase::MOVE => {
                if let Some((t0, (sx, sy), 0)) = self.fallback_hold {
                    let w = i64::from((self.display.right - self.display.left).max(1));
                    let h = i64::from((self.display.bottom - self.display.top).max(1));
                    let dx = (i64::from(p.x) - i64::from(sx)) * w / 65535;
                    let dy = (i64::from(p.y) - i64::from(sy)) * h / 65535;
                    let slop = i64::from(FALLBACK_LONG_PRESS_SLOP_PX);
                    if dx * dx + dy * dy > slop * slop {
                        self.fallback_hold = Some((t0, (sx, sy), 2));
                    }
                }
                let move_in = self.mouse_abs(p.x, p.y, MOUSE_EVENT_FLAGS(0));
                self.send_inputs(&[move_in])
            }
            phase::UP | phase::CANCEL => {
                if p.phase == phase::CANCEL {
                    self.touch_warn(&format!("touch id{} CANCEL from client (mouse fallback)", p.id));
                }
                if self.fallback_touch_id == Some(p.id) {
                    self.fallback_touch_id = None;
                    // After a long-press right click the left button was already released.
                    let long_fired = self.fallback_hold.take().is_some_and(|h| h.2 == 1);
                    let move_in = self.mouse_abs(p.x, p.y, MOUSE_EVENT_FLAGS(0));
                    if long_fired {
                        self.send_inputs(&[move_in])
                    } else {
                        let up_in = self.mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
                        self.send_inputs(&[move_in, up_in])
                    }
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    fn inject_touch(&mut self, points: &[TouchPoint]) -> Result<()> {
        if points.is_empty() {
            return Ok(());
        }
        if self.fallback_touch_id.is_some() {
            return self.inject_touch_as_mouse(points);
        }
        self.maybe_recreate_touch_dev();
        let Some(touch_dev) = self.touch_dev else {
            self.touch_warn("no synthetic touch device -> mouse fallback");
            return self.inject_touch_as_mouse(points);
        };
        let now = Instant::now();

        // Sanitise against the contacts Windows actually knows: a MOVE/UP for a contact that was
        // never put down (e.g. after a failed injection cleared the state) makes every following
        // `InjectSyntheticPointerInput` fail -> an error / fallback storm. Drop those instead.
        let pts: Vec<&TouchPoint> = points
            .iter()
            .filter(|p| match p.phase {
                phase::DOWN => self.contacts.contains_key(&p.id) || (self.contacts.len() as u32) < MAX_CONTACTS,
                _ => self.contacts.contains_key(&p.id),
            })
            .collect();
        if pts.is_empty() {
            let desc: Vec<String> = points.iter().map(|p| format!("id{}/ph{}", p.id, p.phase)).collect();
            self.touch_warn(&format!("dropped {} (contact unknown to Windows / limit; known={})", desc.join(","), self.contacts.len()));
            return Ok(());
        }

        // Rate cap: pure MOVE frames for contacts injected < MIN_MOVE_INTERVAL ago only refresh the
        // stored position (it is re-sent with the next frame / UP), so a 240 Hz stream cannot flood
        // every app's message queue.
        if pts.iter().all(|p| p.phase == phase::MOVE)
            && pts.iter().all(|p| self.last_touch_inject.get(&p.id).is_some_and(|t| now.duration_since(*t) < MIN_MOVE_INTERVAL))
        {
            for p in &pts {
                let pos = self.map(p.x, p.y);
                self.contacts.insert(p.id, pos);
            }
            return Ok(());
        }

        let mut infos: Vec<POINTER_TYPE_INFO> = Vec::new();
        // Contacts that continue but are absent from this event: no-move update.
        let mentioned: Vec<u8> = pts.iter().map(|p| p.id).collect();
        let carried: Vec<(u8, (i32, i32))> = self
            .contacts
            .iter()
            .filter(|(id, _)| !mentioned.contains(id))
            .map(|(id, pos)| (*id, *pos))
            .collect();
        for (id, (x, y)) in carried {
            infos.push(touch_info(id, POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, x, y, 512));
        }
        let mut staged: Vec<(u8, u8, (i32, i32))> = Vec::new();
        for p in &pts {
            let (x, y) = self.map(p.x, p.y);
            let pressure = ((p.pressure as u32 * 1024) / 65535).clamp(1, 1024);
            let known = self.contacts.contains_key(&p.id);
            let flags = match p.phase {
                // A repeated DOWN for a live contact is just an update (NEW twice is rejected).
                phase::DOWN if known => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                phase::DOWN => POINTER_FLAG_NEW | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                phase::MOVE => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                phase::CANCEL => POINTER_FLAG_UP | POINTER_FLAG_CANCELED,
                _ => POINTER_FLAG_UP,
            };
            if p.phase == phase::CANCEL {
                self.touch_warn(&format!("touch id{} CANCEL from client -> POINTER_FLAG_CANCELED", p.id));
            }
            infos.push(touch_info(p.id, flags, x, y, pressure));
            staged.push((p.id, p.phase, (x, y)));
        }
        infos.truncate(MAX_CONTACTS as usize);
        // SAFETY: valid device handle + initialised POINTER_TYPE_INFO array.
        if let Err(e) = unsafe { InjectSyntheticPointerInput(touch_dev, &infos) } {
            if e.code() == E_ACCESSDENIED {
                self.access_denied_detected = true;
            }
            self.contacts.clear();
            self.last_touch_inject.clear();
            self.touch_fail += 1;
            self.touch_warn(&format!("InjectSyntheticPointerInput failed #{} ({e}); falling back to mouse", self.touch_fail));
            if self.touch_fail >= 3 {
                // Wedged device: drop it and retry creation only after a back-off (no storm).
                // SAFETY: we own the handle.
                unsafe { DestroySyntheticPointerDevice(touch_dev) };
                self.touch_dev = None;
                self.touch_retry_at = Some(now + DEVICE_RETRY_BACKOFF);
                crate::control::log(
                    crate::control::Level::Warn,
                    &format!("input: InjectSyntheticPointerInput(touch) failed {} times ({e}); touch -> mouse for {}s", self.touch_fail, DEVICE_RETRY_BACKOFF.as_secs()),
                );
            }
            return self.inject_touch_as_mouse(points);
        }
        self.touch_fail = 0;
        for (id, ph, pos) in staged {
            if ph == phase::UP || ph == phase::CANCEL {
                self.contacts.remove(&id);
                self.last_touch_inject.remove(&id);
            } else {
                self.contacts.insert(id, pos);
                self.last_touch_inject.insert(id, now);
            }
        }
        self.fallback_touch_id = None;
        Ok(())
    }

    /// True while any touch/pen/mouse-fallback contact is held down (heartbeat needed).
    fn has_held(&self) -> bool {
        !self.contacts.is_empty() || self.pen_down || self.fallback_touch_id.is_some()
    }

    /// Hold heartbeat: called by the `rv-input` thread after >= [`HOLD_HEARTBEAT`] without events.
    /// Re-injects held touch/pen contacts at their last position (UPDATE) so Windows sees a
    /// continuous hold; in mouse-fallback mode turns a long still press into a right click.
    fn heartbeat(&mut self) {
        let now = Instant::now();
        if !self.has_held() {
            self.hb_logged = false;
            return;
        }
        if !self.hb_logged {
            self.hb_logged = true;
            crate::control::log(
                crate::control::Level::Info,
                &format!(
                    "input: touch hold heartbeat ({} contacts{})",
                    self.contacts.len() + usize::from(self.fallback_touch_id.is_some()),
                    if self.pen_down { " + pen" } else { "" }
                ),
            );
        }
        // Touch contacts via the synthetic device.
        if let (Some(dev), false) = (self.touch_dev, self.contacts.is_empty()) {
            let stale = self
                .contacts
                .keys()
                .any(|id| self.last_touch_inject.get(id).is_none_or(|t| now.duration_since(*t) >= HOLD_HEARTBEAT));
            if stale {
                let infos: Vec<POINTER_TYPE_INFO> = self
                    .contacts
                    .iter()
                    .take(MAX_CONTACTS as usize)
                    .map(|(id, (x, y))| touch_info(*id, POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, *x, *y, 512))
                    .collect();
                // SAFETY: valid device handle + initialised POINTER_TYPE_INFO array.
                if let Err(e) = unsafe { InjectSyntheticPointerInput(dev, &infos) } {
                    if e.code() == E_ACCESSDENIED {
                        self.access_denied_detected = true;
                    }
                    self.touch_warn(&format!("hold heartbeat inject failed ({e}); dropping {} contacts", self.contacts.len()));
                    self.contacts.clear();
                    self.last_touch_inject.clear();
                } else {
                    let ids: Vec<u8> = self.contacts.keys().copied().collect();
                    for id in ids {
                        self.last_touch_inject.insert(id, now);
                    }
                }
            }
        }
        // Pen held.
        if self.pen_down && self.pen_last_inject.is_none_or(|t| now.duration_since(t) >= HOLD_HEARTBEAT) {
            if let Some(dev) = self.pen_dev {
                let (pressure, tx, ty, buttons) = self.pen_last;
                let (px, py) = self.pen_pos;
                let mut pen = POINTER_PEN_INFO::default();
                pen.pointerInfo = POINTER_INFO {
                    pointerType: PT_PEN,
                    pointerId: 0,
                    pointerFlags: POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                    ptPixelLocation: POINT { x: px, y: py },
                    ..Default::default()
                };
                pen.penMask = PEN_MASK_PRESSURE | PEN_MASK_TILT_X | PEN_MASK_TILT_Y;
                pen.pressure = (pressure as u32 * 1024 / 65535).min(1024);
                pen.tiltX = i32::from(tx).clamp(-90, 90);
                pen.tiltY = i32::from(ty).clamp(-90, 90);
                if buttons & 1 != 0 {
                    pen.penFlags |= PEN_FLAG_BARREL;
                }
                if buttons & 2 != 0 {
                    pen.penFlags |= PEN_FLAG_ERASER;
                }
                let info = POINTER_TYPE_INFO { r#type: PT_PEN, Anonymous: POINTER_TYPE_INFO_0 { penInfo: pen } };
                // SAFETY: as above.
                let _ = unsafe { InjectSyntheticPointerInput(dev, &[info]) };
                self.pen_last_inject = Some(now);
            }
        }
        // Mouse fallback: left button is already held; long still press -> right click.
        if let (Some(_), Some((t0, (sx, sy), 0))) = (self.fallback_touch_id, self.fallback_hold) {
            if now.duration_since(t0) >= FALLBACK_LONG_PRESS {
                self.fallback_hold = Some((t0, (sx, sy), 1));
                crate::control::log(crate::control::Level::Info, "input: mouse-fallback long-press -> right click");
                let inps = [
                    self.mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0),
                    self.mouse(MOUSEEVENTF_RIGHTDOWN, 0, 0, 0),
                    self.mouse(MOUSEEVENTF_RIGHTUP, 0, 0, 0),
                ];
                let _ = self.send_inputs(&inps);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inject_pen(&mut self, x: u16, y: u16, pressure: u16, tilt_x: i8, tilt_y: i8, buttons: u8, ph: u8) -> Result<()> {
        let Some(pen_dev) = self.pen_dev else {
            return Ok(());
        };
        let (px, py) = self.map(x, y);
        self.pen_pos = (px, py);
        self.pen_last = (pressure, tilt_x, tilt_y, buttons);
        self.pen_last_inject = Some(Instant::now());
        let mut flags = match ph {
            phase::DOWN => POINTER_FLAG_NEW | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
            phase::MOVE if self.pen_down => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            phase::MOVE => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE, // hover
            _ => {
                self.pen_down = false;
                POINTER_FLAG_UP
            }
        };
        if ph == phase::CANCEL {
            flags |= POINTER_FLAG_CANCELED;
        }
        let mut pen = POINTER_PEN_INFO::default();
        pen.pointerInfo = POINTER_INFO {
            pointerType: PT_PEN,
            pointerId: 0,
            pointerFlags: flags,
            ptPixelLocation: POINT { x: px, y: py },
            ..Default::default()
        };
        pen.penMask = PEN_MASK_PRESSURE | PEN_MASK_TILT_X | PEN_MASK_TILT_Y;
        pen.pressure = (pressure as u32 * 1024 / 65535).min(1024);
        pen.tiltX = i32::from(tilt_x).clamp(-90, 90);
        pen.tiltY = i32::from(tilt_y).clamp(-90, 90);
        // bit0 barrel, bit1 eraser (ASSUMPTION about rv-proto's `buttons` layout).
        if buttons & 1 != 0 {
            pen.penFlags |= PEN_FLAG_BARREL;
        }
        if buttons & 2 != 0 {
            pen.penFlags |= PEN_FLAG_ERASER;
        }
        let info = POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 { penInfo: pen },
        };
        if let Err(e) = unsafe { InjectSyntheticPointerInput(pen_dev, &[info]) } {
            if e.code() == E_ACCESSDENIED {
                self.access_denied_detected = true;
            }
            return Err(e.into());
        }
        if ph == phase::DOWN {
            self.pen_down = true;
        }
        Ok(())
    }

    fn inject_text(&mut self, s: &str) -> Result<()> {
        let mut v = Vec::new();
        let shift_scan = unsafe {
            let sc = MapVirtualKeyW(u32::from(VK_LSHIFT.0), MAPVK_VK_TO_VSC) as u16;
            if sc != 0 { sc } else { 0x2A }
        };
        let ctrl_scan = unsafe {
            let sc = MapVirtualKeyW(u32::from(VK_LCONTROL.0), MAPVK_VK_TO_VSC) as u16;
            if sc != 0 { sc } else { 0x1D }
        };
        let alt_scan = unsafe {
            let sc = MapVirtualKeyW(u32::from(VK_LMENU.0), MAPVK_VK_TO_VSC) as u16;
            if sc != 0 { sc } else { 0x38 }
        };
        let mut scancode_chars = 0usize;
        for ch in s.chars() {
            // On Winlogon/LogonUI, KEYEVENTF_UNICODE (VK_PACKET) is ignored by password controls;
            // map printable characters (including Shift/Ctrl/AltGr modifiers) to hardware scancodes.
            let scancode_mapping: Option<(u16, u8)> = match ch {
                '\n' | '\r' => {
                    let sc = unsafe { MapVirtualKeyW(u32::from(VK_RETURN.0), MAPVK_VK_TO_VSC) as u16 };
                    (sc != 0).then_some((sc, 0))
                }
                '\t' => {
                    let sc = unsafe { MapVirtualKeyW(u32::from(VK_TAB.0), MAPVK_VK_TO_VSC) as u16 };
                    (sc != 0).then_some((sc, 0))
                }
                '\x20'..='\x7E' => {
                    let res = unsafe { VkKeyScanW(ch as u16) };
                    if res != -1 {
                        let vk = (res & 0xFF) as u16;
                        let mods = ((res >> 8) & 0xFF) as u8;
                        // Allow Shift (0x01), Ctrl (0x02), Alt (0x04) (including AltGr = Ctrl+Alt).
                        if mods & !0x07 == 0 {
                            let sc = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16 };
                            (sc != 0).then_some((sc, mods))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((scan, mods)) = scancode_mapping {
                scancode_chars += 1;
                let need_shift = (mods & 0x01) != 0;
                let need_ctrl = (mods & 0x02) != 0;
                let need_alt = (mods & 0x04) != 0;
                if need_ctrl {
                    v.push(self.key(0, ctrl_scan, KEYEVENTF_SCANCODE));
                }
                if need_alt {
                    v.push(self.key(0, alt_scan, KEYEVENTF_SCANCODE));
                }
                if need_shift {
                    v.push(self.key(0, shift_scan, KEYEVENTF_SCANCODE));
                }
                v.push(self.key(0, scan, KEYEVENTF_SCANCODE));
                v.push(self.key(0, scan, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP));
                if need_shift {
                    v.push(self.key(0, shift_scan, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP));
                }
                if need_alt {
                    v.push(self.key(0, alt_scan, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP));
                }
                if need_ctrl {
                    v.push(self.key(0, ctrl_scan, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP));
                }
            } else {
                let mut buf = [0u16; 2];
                for u in ch.encode_utf16(&mut buf).iter().copied() {
                    v.push(self.key(0, u, KEYEVENTF_UNICODE));
                    v.push(self.key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
        }
        if self.on_secure_desktop && scancode_chars > 0 && !self.secure_text_logged {
            self.secure_text_logged = true;
            crate::control::log(crate::control::Level::Info, "input: secure desktop: typed text injected as scancodes");
        }
        self.send_inputs(&v)
    }
}

fn touch_info(id: u8, flags: POINTER_FLAGS, x: i32, y: i32, pressure: u32) -> POINTER_TYPE_INFO {
    let mut t = POINTER_TOUCH_INFO::default();
    t.pointerInfo = POINTER_INFO {
        pointerType: PT_TOUCH,
        pointerId: u32::from(id),
        pointerFlags: flags,
        ptPixelLocation: POINT { x, y },
        ..Default::default()
    };
    t.touchMask = TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE;
    t.rcContact = windows::Win32::Foundation::RECT {
        left: x - 2,
        top: y - 2,
        right: x + 2,
        bottom: y + 2,
    };
    t.orientation = 90;
    t.pressure = pressure;
    POINTER_TYPE_INFO {
        r#type: PT_TOUCH,
        Anonymous: POINTER_TYPE_INFO_0 { touchInfo: t },
    }
}

impl Drop for RawInjector {
    fn drop(&mut self) {
        self.release_all_raw();
        unsafe {
            if let Some(d) = self.touch_dev.take() {
                DestroySyntheticPointerDevice(d);
            }
            if let Some(d) = self.pen_dev.take() {
                DestroySyntheticPointerDevice(d);
            }
        }
    }
}

impl RawInjector {
    fn inject_raw(&mut self, ev: &InputEvent) -> Result<()> {
        match ev {
            InputEvent::MouseRel { dx, dy } => {
                let inp = self.mouse(MOUSEEVENTF_MOVE, i32::from(*dx), i32::from(*dy), 0);
                self.send_inputs(&[inp])
            }
            InputEvent::MouseAbs { x, y } => {
                let inp = self.mouse_abs(*x, *y, MOUSE_EVENT_FLAGS(0));
                self.send_inputs(&[inp])
            }
            InputEvent::MouseButton { button, down } => {
                // 0 left, 1 right, 2 middle, 3 X1, 4 X2 (ASSUMPTION about rv-proto numbering).
                let (f, data) = match (button, down) {
                    (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (3, true) => (MOUSEEVENTF_XDOWN, 1),
                    (3, false) => (MOUSEEVENTF_XUP, 1),
                    (4, true) => (MOUSEEVENTF_XDOWN, 2),
                    (4, false) => (MOUSEEVENTF_XUP, 2),
                    _ => return Ok(()),
                };
                let inp = self.mouse(f, 0, 0, data);
                self.send_inputs(&[inp])
            }
            InputEvent::Wheel { dx, dy } => {
                // Units assumed to be WHEEL_DELTA-style (120 = one notch).
                let mut v = Vec::new();
                if *dy != 0 {
                    v.push(self.mouse(MOUSEEVENTF_WHEEL, 0, 0, i32::from(*dy)));
                }
                if *dx != 0 {
                    v.push(self.mouse(MOUSEEVENTF_HWHEEL, 0, 0, i32::from(*dx)));
                }
                self.send_inputs(&v)
            }
            InputEvent::Key { scancode, extended, down } => {
                let mut f = KEYEVENTF_SCANCODE;
                if *extended {
                    f |= KEYEVENTF_EXTENDEDKEY;
                }
                if !*down {
                    f |= KEYEVENTF_KEYUP;
                }
                let inp = self.key(0, *scancode, f);
                let r = self.send_inputs(&[inp]);
                match &r {
                    Ok(()) => {
                        if *down {
                            self.held_keys.insert((*scancode, *extended));
                        } else {
                            self.held_keys.remove(&(*scancode, *extended));
                        }
                    }
                    Err(e) => {
                        let err = std::io::Error::last_os_error();
                        self.key_warn(&format!(
                            "scancode 0x{scancode:02x}{} {}: {e} (os: {err})",
                            if *extended { " ext" } else { "" },
                            if *down { "down" } else { "up" },
                        ));
                    }
                }
                r
            }
            InputEvent::Text(s) => {
                let r = self.inject_text(s);
                if let Err(e) = &r {
                    let err = std::io::Error::last_os_error();
                    self.key_warn(&format!("text ({} chars): {e} (os: {err})", s.chars().count()));
                }
                r
            }
            InputEvent::Touch { points } => self.inject_touch(points),
            InputEvent::Pen { x, y, pressure, tilt_x, tilt_y, buttons, phase } => {
                self.inject_pen(*x, *y, *pressure, *tilt_x, *tilt_y, *buttons, *phase)
            }
            InputEvent::SecureAttention => send_sas(),
        }
    }
}

type SendSasFn = unsafe extern "system" fn(windows::core::BOOL);

fn resolve_send_sas() -> std::result::Result<SendSasFn, String> {
    use std::sync::OnceLock;

    static SEND_SAS: OnceLock<std::result::Result<SendSasFn, String>> = OnceLock::new();
    SEND_SAS
        .get_or_init(|| {
            const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
            #[link(name = "kernel32")]
            extern "system" {
                fn LoadLibraryExW(
                    lp_lib_file_name: *const u16,
                    h_file: *mut core::ffi::c_void,
                    dw_flags: u32,
                ) -> *mut core::ffi::c_void;
                fn GetProcAddress(
                    h_module: *mut core::ffi::c_void,
                    lp_proc_name: *const u8,
                ) -> *const core::ffi::c_void;
                fn FreeLibrary(h_module: *mut core::ffi::c_void) -> i32;
            }
            // SAFETY: Load `sas.dll` strictly from System32 and resolve `SendSAS`.
            // On success the library remains loaded for the process lifetime so the cached
            // function pointer stays valid; on lookup failure the handle is freed.
            unsafe {
                let module = LoadLibraryExW(
                    windows::core::w!("sas.dll").as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
                if module.is_null() {
                    let err = windows::core::Error::from_thread();
                    return Err(format!("LoadLibraryExW(sas.dll): {err}"));
                }
                let proc = GetProcAddress(module, windows::core::s!("SendSAS").as_ptr());
                if proc.is_null() {
                    let err = windows::core::Error::from_thread();
                    FreeLibrary(module);
                    return Err(format!("GetProcAddress(SendSAS): {err}"));
                }
                Ok(std::mem::transmute::<*const core::ffi::c_void, SendSasFn>(proc))
            }
        })
        .clone()
}

/// Sends a Software Secure Attention Sequence (Ctrl+Alt+Del) via `sas.dll!SendSAS(FALSE)`.
/// Requires running as LocalSystem (`RemoteViewSvc`) with the `SoftwareSASGeneration`
/// policy enabled.
fn send_sas() -> Result<()> {
    if !crate::session_state::running_as_system() {
        return Err(HostError::Unsupported(
            "Ctrl+Alt+Del cần dịch vụ RemoteViewSvc (SYSTEM)",
        ));
    }
    let f = resolve_send_sas().map_err(HostError::Os)?;
    // SAFETY: `f` is the resolved `VOID WINAPI SendSAS(BOOL AsUser)` entry point in `sas.dll`.
    // Passing `BOOL(0)` (`asUser = FALSE`) is the documented LocalSystem service mode.
    unsafe { f(windows::core::BOOL(0)) };
    crate::control::log(crate::control::Level::Info, "input: SendSAS(FALSE) invoked");
    Ok(())
}

// ---------------------------------------------------------------------------
// User-token + TokenUIAccess = 1 input helper fallback (Windows 11 24H2/25H2)
// ---------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Enables a named privilege (e.g. `"SeTcbPrivilege"`) on `token` using
/// `LookupPrivilegeValueW` + `AdjustTokenPrivileges` and verifies `ERROR_NOT_ALL_ASSIGNED`.
fn enable_privilege(token: HANDLE, priv_name: &str) -> std::result::Result<(), String> {
    let wname = wide(priv_name);
    let mut luid = LUID::default();
    // SAFETY: valid NUL-terminated privilege name and LUID out pointer.
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(wname.as_ptr()), &mut luid) }
        .map_err(|e| format!("LookupPrivilegeValueW({priv_name}): {e}"))?;
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: valid token handle and initialized TOKEN_PRIVILEGES.
    unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }
        .map_err(|e| format!("AdjustTokenPrivileges({priv_name}): {e}"))?;
    // SAFETY: GetLastError checks whether the privilege was actually assigned to the token.
    if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        return Err(format!("AdjustTokenPrivileges({priv_name}): ERROR_NOT_ALL_ASSIGNED"));
    }
    Ok(())
}

fn create_kill_on_close_job() -> Option<HANDLE> {
    // SAFETY: anonymous Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    unsafe {
        let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .is_err()
        {
            let _ = CloseHandle(job);
            return None;
        }
        Some(job)
    }
}

enum HelperInjectResult {
    Ok,
    InjectFailed,
    BrokenPipe(String),
}

/// Lightweight child process (`<exe> --input-helper`) running under the active console user's
/// token (`WTSQueryUserToken`) elevated with `TokenUIAccess = 1` via `SeTcbPrivilege`.
/// Used on `Default` desktop only when LocalSystem hits `0x80070005` / `SendInput 0/N`.
struct InputHelperClient {
    process: HANDLE,
    job: Option<HANDLE>,
    stdin: std::fs::File,
    stdout: std::fs::File,
    pid: u32,
}

// SAFETY: handles are owned exclusively by the `rv-input` thread.
unsafe impl Send for InputHelperClient {}

impl InputHelperClient {
    /// Spawns `--input-helper` on `winsta0\default` under the logged-on user's token with `TokenUIAccess=1`.
    fn spawn(display: Rect) -> std::result::Result<Self, String> {
        unsafe {
            let session = WTSGetActiveConsoleSessionId();
            if session == 0xFFFF_FFFF || session == 0 {
                return Err(format!("no active console session ({session})"));
            }

            let mut me = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut me)
                .map_err(|e| format!("OpenProcessToken: {e}"))?;
            let tcb_res = enable_privilege(me, "SeTcbPrivilege");
            let _ = enable_privilege(me, "SeAssignPrimaryTokenPrivilege");
            let _ = enable_privilege(me, "SeIncreaseQuotaPrivilege");
            let _ = CloseHandle(me);
            if let Err(e) = tcb_res {
                crate::control::log(
                    crate::control::Level::Warn,
                    &format!("input-helper: {e}"),
                );
            }

            let mut user_tok = HANDLE::default();
            WTSQueryUserToken(session, &mut user_tok)
                .map_err(|e| format!("WTSQueryUserToken(session {session}): {e}"))?;

            let mut primary = HANDLE::default();
            let dup = DuplicateTokenEx(
                user_tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            );
            let _ = CloseHandle(user_tok);
            dup.map_err(|e| format!("DuplicateTokenEx(user): {e}"))?;

            let ui_access: u32 = 1;
            match SetTokenInformation(
                primary,
                TokenUIAccess,
                &ui_access as *const u32 as *const c_void,
                4,
            ) {
                Ok(()) => crate::control::log(
                    crate::control::Level::Info,
                    &format!("input-helper: user token TokenUIAccess=1 granted (session {session})"),
                ),
                Err(e) => crate::control::log(
                    crate::control::Level::Warn,
                    &format!("input-helper: SetTokenInformation(TokenUIAccess=1) failed (session {session}): {e}"),
                ),
            }
            Self::spawn_with_token(display, primary, r"winsta0\default")
        }
    }

    /// Spawns `--input-helper` directly on `winsta0\winlogon` under a LocalSystem token bound to
    /// the active console session (with `TokenUIAccess=0`, matching native Winlogon/LogonUI).
    /// Used when `--host-worker` (started on `winsta0\default` with `TokenUIAccess=1`) receives
    /// `SendInput` `ERROR_ACCESS_DENIED` on the Winlogon secure desktop.
    fn spawn_winlogon(display: Rect) -> std::result::Result<Self, String> {
        unsafe {
            let session = WTSGetActiveConsoleSessionId();
            if session == 0xFFFF_FFFF {
                return Err(format!("no active console session ({session})"));
            }
            let mut me = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_QUERY
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID
                    | TOKEN_ADJUST_PRIVILEGES,
                &mut me,
            )
            .map_err(|e| format!("OpenProcessToken(winlogon): {e}"))?;
            let _ = enable_privilege(me, "SeTcbPrivilege");
            let _ = enable_privilege(me, "SeAssignPrimaryTokenPrivilege");
            let _ = enable_privilege(me, "SeIncreaseQuotaPrivilege");

            let mut primary = HANDLE::default();
            let dup = DuplicateTokenEx(
                me,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            );
            let _ = CloseHandle(me);
            dup.map_err(|e| format!("DuplicateTokenEx(winlogon): {e}"))?;

            if let Err(e) = SetTokenInformation(
                primary,
                TokenSessionId,
                &session as *const u32 as *const c_void,
                4,
            ) {
                let _ = CloseHandle(primary);
                return Err(format!("SetTokenInformation(SessionId {session}): {e}"));
            }
            // Clear TokenUIAccess on the Winlogon LocalSystem helper so it matches native Winlogon.
            let ui_access: u32 = 0;
            let _ = SetTokenInformation(
                primary,
                TokenUIAccess,
                &ui_access as *const u32 as *const c_void,
                4,
            );
            crate::control::log(
                crate::control::Level::Info,
                &format!("input-helper: spawning LocalSystem winlogon helper on winsta0\\winlogon (session {session})"),
            );
            Self::spawn_with_token(display, primary, r"winsta0\winlogon")
        }
    }

    /// Takes ownership of `primary` (always closed inside) and spawns `--input-helper` on `desktop_name`.
    unsafe fn spawn_with_token(
        display: Rect,
        primary: HANDLE,
        desktop_name: &str,
    ) -> std::result::Result<Self, String> {
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(primary);
                }
                return Err(format!("current_exe: {e}"));
            }
        };
        let mut cmdw = wide(&format!("\"{}\" {INPUT_HELPER_FLAG}", exe.to_string_lossy()));
        let mut desktop = wide(desktop_name);
        unsafe {
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: std::ptr::null_mut(),
                bInheritHandle: true.into(),
            };
            let (mut in_r, mut in_w, mut out_r, mut out_w) = (
                HANDLE::default(),
                HANDLE::default(),
                HANDLE::default(),
                HANDLE::default(),
            );
            let close_all = |hs: &[HANDLE]| {
                for h in hs {
                    if !h.is_invalid() {
                        let _ = CloseHandle(*h);
                    }
                }
            };
            let pipes = CreatePipe(&mut in_r, &mut in_w, Some(&sa), 0)
                .and_then(|_| CreatePipe(&mut out_r, &mut out_w, Some(&sa), 0))
                .and_then(|_| SetHandleInformation(in_w, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)))
                .and_then(|_| SetHandleInformation(out_r, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)));
            if let Err(e) = pipes {
                close_all(&[in_r, in_w, out_r, out_w, primary]);
                return Err(format!("CreatePipe: {e}"));
            }

            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: in_r,
                hStdOutput: out_w,
                hStdError: HANDLE::default(),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let job = create_kill_on_close_job();
            let created = CreateProcessAsUserW(
                Some(primary),
                PCWSTR::null(),
                Some(PWSTR(cmdw.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            );
            close_all(&[in_r, out_w, primary]);
            if let Err(e) = created {
                close_all(&[in_w, out_r]);
                if let Some(j) = job {
                    let _ = CloseHandle(j);
                }
                return Err(format!("CreateProcessAsUserW(input-helper): {e}"));
            }

            if let Some(j) = job {
                if let Err(e) = AssignProcessToJobObject(j, pi.hProcess) {
                    crate::control::log(
                        crate::control::Level::Warn,
                        &format!("input-helper: AssignProcessToJobObject failed: {e}"),
                    );
                }
            }
            let resumed = ResumeThread(pi.hThread);
            let _ = CloseHandle(pi.hThread);
            if resumed == u32::MAX {
                let _ = TerminateProcess(pi.hProcess, 1);
                let _ = CloseHandle(pi.hProcess);
                close_all(&[in_w, out_r]);
                if let Some(j) = job {
                    let _ = CloseHandle(j);
                }
                return Err("ResumeThread(input-helper) failed".into());
            }

            let mut client = Self {
                process: pi.hProcess,
                job,
                stdin: std::fs::File::from_raw_handle(in_w.0),
                stdout: std::fs::File::from_raw_handle(out_r.0),
                pid: pi.dwProcessId,
            };

            let mut ready = [0u8; 1];
            client
                .stdout
                .read_exact(&mut ready)
                .map_err(|e| format!("input-helper startup handshake failed: {e}"))?;
            if ready[0] != HELPER_REPLY_READY {
                return Err(format!("input-helper unexpected ready byte 0x{:02x}", ready[0]));
            }
            client
                .set_display(display)
                .map_err(|e| format!("input-helper initial set_display failed: {e}"))?;
            Ok(client)
        }
    }

    fn set_display(&mut self, rect: Rect) -> io::Result<()> {
        HelperMsg::SetDisplay(rect).write_to(&mut self.stdin)?;
        self.stdin.flush()
    }

    fn heartbeat(&mut self) -> io::Result<()> {
        HelperMsg::Heartbeat.write_to(&mut self.stdin)?;
        self.stdin.flush()
    }

    fn release_all(&mut self) -> io::Result<()> {
        HelperMsg::ReleaseAll.write_to(&mut self.stdin)?;
        self.stdin.flush()
    }

    fn inject(&mut self, ev: &InputEvent) -> HelperInjectResult {
        if let Err(e) = HelperMsg::Inject(ev.clone())
            .write_to(&mut self.stdin)
            .and_then(|_| self.stdin.flush())
        {
            return HelperInjectResult::BrokenPipe(e.to_string());
        }
        let mut reply = [0u8; 1];
        if let Err(e) = self.stdout.read_exact(&mut reply) {
            return HelperInjectResult::BrokenPipe(e.to_string());
        }
        if reply[0] == HELPER_REPLY_OK {
            HelperInjectResult::Ok
        } else {
            HelperInjectResult::InjectFailed
        }
    }
}

impl Drop for InputHelperClient {
    fn drop(&mut self) {
        let _ = HelperMsg::Shutdown.write_to(&mut self.stdin);
        let _ = self.stdin.flush();
        // SAFETY: we own `job` and `process`. Closing `job` with KILL_ON_JOB_CLOSE immediately
        // terminates the helper if it has not already exited cleanly.
        unsafe {
            if let Some(j) = self.job.take() {
                let _ = CloseHandle(j);
            } else {
                let _ = TerminateProcess(self.process, 0);
            }
            let _ = CloseHandle(self.process);
        }
    }
}

/// Entry point of `<exe> --input-helper`: runs under the console user's UIAccess token on the
/// `Default` desktop, receiving binary-framed [`HelperMsg`] commands on stdin and replying with
/// 1-byte status codes on stdout.
pub fn run_input_helper() -> i32 {
    let _ = crate::session_state::set_dpi_aware();
    let secure = crate::session_state::desktop_locked();
    let mut raw = match RawInjector::new(Rect::default(), !secure) {
        Ok(r) => r,
        Err(_) => return 1,
    };
    raw.set_secure_desktop(secure);
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    if stdout.write_all(&[HELPER_REPLY_READY]).is_err() || stdout.flush().is_err() {
        return 1;
    }
    loop {
        match HelperMsg::read_from(&mut stdin) {
            Ok(HelperMsg::SetDisplay(r)) => raw.set_display(r),
            Ok(HelperMsg::Inject(ev)) => {
                let status = if raw.inject_raw(&ev).is_ok() {
                    HELPER_REPLY_OK
                } else {
                    HELPER_REPLY_ERR
                };
                if stdout.write_all(&[status]).is_err() || stdout.flush().is_err() {
                    break;
                }
            }
            Ok(HelperMsg::ReleaseAll) => raw.release_all_raw(),
            Ok(HelperMsg::Heartbeat) => raw.heartbeat(),
            Ok(HelperMsg::Shutdown) | Err(_) => break,
        }
    }
    0
}

fn is_access_denied_or_zero_send(res: &Result<()>) -> bool {
    match res {
        Ok(()) => false,
        Err(HostError::Os(msg)) => {
            msg.contains("0x80070005")
                || msg.contains("Access is denied")
                || msg.contains("SendInput injected 0/")
        }
        Err(_) => false,
    }
}

enum InputCmd {
    Inject(InputEvent, std::sync::mpsc::SyncSender<Result<()>>),
    SetDisplay(Rect),
    ReleaseAll,
    Reattach(std::sync::mpsc::SyncSender<()>),
    Shutdown,
}

struct InputWorker {
    tx: std::sync::mpsc::SyncSender<InputCmd>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl InputWorker {
    fn spawn(display: Rect) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<InputCmd>(128);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let join = std::thread::Builder::new()
            .name("rv-input".into())
            .spawn(move || Self::run(display, rx, ready_tx))
            .map_err(|e| HostError::Os(format!("spawn rv-input: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { tx, join: Some(join) }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err(HostError::Os("rv-input exited during startup".into()))
            }
        }
    }

    fn run(
        display: Rect,
        rx: std::sync::mpsc::Receiver<InputCmd>,
        ready_tx: std::sync::mpsc::SyncSender<Result<()>>,
    ) {
        let is_system = crate::session_state::running_as_system();
        let mut follower = crate::session_state::DesktopFollower::new(
            "input",
            Duration::from_millis(50),
            true,
        );
        // Attach to the current input desktop ONCE on this clean thread BEFORE calling
        // CreateSyntheticPointerDevice so this thread starts on the exact active desktop.
        let _ = follower.poll_now();
        let mut current_desktop = follower.current_name().map(str::to_string);
        let start_on_default = !is_system
            || current_desktop.as_deref().is_some_and(|n| n.eq_ignore_ascii_case("default"));
        let mut raw = match RawInjector::new(display, start_on_default) {
            Ok(r) => r,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        raw.set_secure_desktop(!start_on_default);
        let _ = ready_tx.send(Ok(()));

        let mut helper: Option<InputHelperClient> = None;
        let mut use_helper_on_default = false;
        let mut use_helper_on_winlogon = false;
        let mut helper_retry_at: Option<Instant> = None;
        // Touch ids / pen currently held through the helper (needs heartbeat too).
        let mut helper_touch: std::collections::BTreeSet<u8> = std::collections::BTreeSet::new();
        let mut helper_pen = false;

        // Switches desktop ONLY when the input desktop name genuinely changed.
        // Returns `false` if Win32 pinned this thread (`0x800700AA`), signaling the loop to exit
        // so `WinInjector` respawns a fresh `rv-input` thread on the new desktop.
        let switch_desktop = |follower: &mut crate::session_state::DesktopFollower,
                              raw: &mut RawInjector,
                              helper: &mut Option<InputHelperClient>,
                              current_desktop: &mut Option<String>,
                              helper_retry_at: &mut Option<Instant>|
         -> bool {
            raw.destroy_devices();
            *helper = None;
            *helper_retry_at = None;
            let ok = follower.force_poll();
            *current_desktop = follower.current_name().map(str::to_string);
            let on_def = current_desktop.as_deref().is_some_and(|n| n.eq_ignore_ascii_case("default"));
            raw.set_secure_desktop(!on_def);
            if ok && on_def {
                raw.recreate_devices();
            }
            ok
        };

        loop {
            let hb_wait = if raw.has_held() || !helper_touch.is_empty() || helper_pen {
                HOLD_HEARTBEAT
            } else {
                Duration::from_millis(50)
            };
            match rx.recv_timeout(hb_wait) {
                Ok(InputCmd::Inject(ev, reply)) => {
                    // Read-only desktop name check (no SetThreadDesktop unless name changed).
                    if follower.peek_desktop_changed().is_some()
                        && !switch_desktop(&mut follower, &mut raw, &mut helper, &mut current_desktop, &mut helper_retry_at)
                    {
                        let _ = reply.send(Err(HostError::Os(
                            "desktop switched; respawning input thread".into(),
                        )));
                        break;
                    }

                    let on_default = current_desktop
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case("default"));

                    // Route through the appropriate desktop-bound helper once direct injection was denied:
                    // - Default desktop: WTSQueryUserToken + TokenUIAccess=1 on winsta0\default
                    // - Winlogon/secure desktop: LocalSystem (TokenUIAccess=0) on winsta0\winlogon
                    let want_helper = if on_default { use_helper_on_default } else { use_helper_on_winlogon };
                    if is_system
                        && want_helper
                        && !matches!(ev, InputEvent::SecureAttention)
                    {
                        if helper.is_none()
                            && helper_retry_at.is_none_or(|t| Instant::now() >= t)
                        {
                            let spawned = if on_default {
                                InputHelperClient::spawn(raw.display)
                            } else {
                                InputHelperClient::spawn_winlogon(raw.display)
                            };
                            match spawned {
                                Ok(h) => {
                                    crate::control::log(
                                        crate::control::Level::Info,
                                        &format!(
                                            "input: {} helper active (pid {})",
                                            if on_default { "user-token UIAccess" } else { "winlogon" },
                                            h.pid
                                        ),
                                    );
                                    helper = Some(h);
                                    helper_retry_at = None;
                                }
                                Err(e) => {
                                    crate::control::log(
                                        crate::control::Level::Warn,
                                        &format!(
                                            "input: failed to spawn {} helper: {e}",
                                            if on_default { "user-token" } else { "winlogon" }
                                        ),
                                    );
                                    helper_retry_at = Some(Instant::now() + HELPER_RETRY_BACKOFF);
                                }
                            }
                        }
                        if let Some(h) = helper.as_mut() {
                            match h.inject(&ev) {
                                HelperInjectResult::Ok => {
                                    match &ev {
                                        InputEvent::Touch { points } => {
                                            for p in points {
                                                if p.phase == phase::UP || p.phase == phase::CANCEL {
                                                    helper_touch.remove(&p.id);
                                                } else {
                                                    helper_touch.insert(p.id);
                                                }
                                            }
                                        }
                                        InputEvent::Pen { phase: ph, .. } => {
                                            helper_pen = *ph == phase::DOWN || (*ph == phase::MOVE && helper_pen);
                                        }
                                        _ => {}
                                    }
                                    let _ = reply.send(Ok(()));
                                    continue;
                                }
                                HelperInjectResult::InjectFailed => {
                                    let _ = reply.send(Err(HostError::Os(
                                        "input helper injection failed".into(),
                                    )));
                                    continue;
                                }
                                HelperInjectResult::BrokenPipe(msg) => {
                                    crate::control::log(
                                        crate::control::Level::Warn,
                                        &format!(
                                            "input: {} helper disconnected ({msg}); will respawn",
                                            if on_default { "user-token" } else { "winlogon" }
                                        ),
                                    );
                                    helper = None;
                                    helper_retry_at = Some(Instant::now() + Duration::from_secs(2));
                                }
                            }
                        }
                    }

                    let res = raw.inject_raw(&ev);
                    let denied = raw.take_access_denied() || is_access_denied_or_zero_send(&res);
                    if is_system
                        && !want_helper
                        && !matches!(ev, InputEvent::SecureAttention)
                        && denied
                    {
                        if on_default {
                            crate::control::log(
                                crate::control::Level::Warn,
                                "input: LocalSystem bị từ chối trên Default desktop (0x80070005 / SendInput 0); chuyển sang tiến trình phụ WTSQueryUserToken + UIAccess (không ngắt video)",
                            );
                            use_helper_on_default = true;
                        } else {
                            crate::control::log(
                                crate::control::Level::Warn,
                                "input: LocalSystem bị từ chối trên Winlogon desktop (0x80070005 / SendInput 0); chuyển sang tiến trình phụ winsta0\\winlogon (không ngắt video)",
                            );
                            use_helper_on_winlogon = true;
                        }
                        raw.release_all_raw();
                        let spawned = if on_default {
                            InputHelperClient::spawn(raw.display)
                        } else {
                            InputHelperClient::spawn_winlogon(raw.display)
                        };
                        match spawned {
                            Ok(mut h) => {
                                crate::control::log(
                                    crate::control::Level::Info,
                                    &format!(
                                        "input: {} helper active (pid {})",
                                        if on_default { "user-token UIAccess" } else { "winlogon" },
                                        h.pid
                                    ),
                                );
                                let retry = h.inject(&ev);
                                helper = Some(h);
                                if matches!(retry, HelperInjectResult::Ok) {
                                    let _ = reply.send(Ok(()));
                                    continue;
                                }
                            }
                            Err(e) => {
                                crate::control::log(
                                    crate::control::Level::Warn,
                                    &format!(
                                        "input: failed to spawn {} helper: {e}",
                                        if on_default { "user-token" } else { "winlogon" }
                                    ),
                                );
                                helper_retry_at = Some(Instant::now() + HELPER_RETRY_BACKOFF);
                            }
                        }
                    }
                    let _ = reply.send(res);
                }
                Ok(InputCmd::SetDisplay(r)) => {
                    raw.set_display(r);
                    if let Some(h) = helper.as_mut() {
                        if h.set_display(r).is_err() {
                            helper = None;
                        }
                    }
                }
                Ok(InputCmd::ReleaseAll) => {
                    helper_touch.clear();
                    helper_pen = false;
                    raw.release_all_raw();
                    if let Some(h) = helper.as_mut() {
                        if h.release_all().is_err() {
                            helper = None;
                        }
                    }
                }
                Ok(InputCmd::Reattach(done)) => {
                    // Never call SetThreadDesktop on the SAME desktop (avoids 0x800700AA spam
                    // when InjectSyntheticPointerInput fails with 0x80070005 on Default).
                    if follower.peek_desktop_changed_now().is_none() {
                        let _ = done.send(());
                        continue;
                    }
                    let ok = switch_desktop(&mut follower, &mut raw, &mut helper, &mut current_desktop, &mut helper_retry_at);
                    let _ = done.send(());
                    if !ok {
                        break;
                    }
                }
                Ok(InputCmd::Shutdown) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if follower.peek_desktop_changed().is_some() {
                        helper_touch.clear();
                        helper_pen = false;
                        if !switch_desktop(&mut follower, &mut raw, &mut helper, &mut current_desktop, &mut helper_retry_at) {
                            break;
                        }
                    }
                    // Hold heartbeat (no-op unless something is held).
                    raw.heartbeat();
                    if !helper_touch.is_empty() || helper_pen {
                        if let Some(h) = helper.as_mut() {
                            if h.heartbeat().is_err() {
                                helper = None;
                                helper_touch.clear();
                                helper_pen = false;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Runs Windows input injection on a clean dedicated thread (`rv-input`) so
/// `CreateSyntheticPointerDevice` never pins the session/capture thread against
/// `SetThreadDesktop` (`ERROR_BUSY` / `0x800700AA`), and can cleanly respawn on
/// desktop switches (`Winlogon <-> Default` / UAC).
pub struct WinInjector {
    display: Rect,
    worker: Option<InputWorker>,
}

impl WinInjector {
    pub fn new(display: Rect) -> Result<Self> {
        let worker = InputWorker::spawn(display)?;
        Ok(Self { display, worker: Some(worker) })
    }

    fn ensure_worker(&mut self) -> Result<&InputWorker> {
        if self.worker.is_none() {
            self.worker = Some(InputWorker::spawn(self.display)?);
        }
        self.worker
            .as_ref()
            .ok_or_else(|| HostError::Os("rv-input worker unavailable".into()))
    }

    fn respawn(&mut self) -> Result<()> {
        if let Some(mut w) = self.worker.take() {
            let _ = w.tx.try_send(InputCmd::Shutdown);
            if let Some(j) = w.join.take() {
                let _ = j.join();
            }
        }
        self.worker = Some(InputWorker::spawn(self.display)?);
        Ok(())
    }

    pub fn set_display(&mut self, display: Rect) {
        self.display = display;
        if let Some(w) = &self.worker {
            if w.tx.send(InputCmd::SetDisplay(display)).is_err() {
                let _ = self.respawn();
            }
        }
    }

    pub fn on_desktop_changed(&mut self) {
        if let Some(w) = &self.worker {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            if w.tx.send(InputCmd::Reattach(tx)).is_ok() {
                let _ = rx.recv_timeout(Duration::from_millis(250));
                return;
            }
        }
        let _ = self.respawn();
    }

    pub fn release_all(&mut self) {
        if let Some(w) = &self.worker {
            let _ = w.tx.try_send(InputCmd::ReleaseAll);
        }
    }
}

impl Drop for WinInjector {
    fn drop(&mut self) {
        if let Some(mut w) = self.worker.take() {
            let _ = w.tx.try_send(InputCmd::Shutdown);
            if let Some(j) = w.join.take() {
                let _ = j.join();
            }
        }
    }
}

impl InputInjector for WinInjector {
    fn inject(&mut self, ev: &InputEvent) -> Result<()> {
        for attempt in 0..2 {
            self.ensure_worker()?;
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let sent = self
                .worker
                .as_ref()
                .is_some_and(|w| w.tx.send(InputCmd::Inject(ev.clone(), tx)).is_ok());
            if !sent {
                self.respawn()?;
                continue;
            }
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(res) => {
                    if res.is_err() && attempt == 0 && self.worker.as_ref().is_some_and(|w| w.tx.try_send(InputCmd::SetDisplay(self.display)).is_err()) {
                        self.respawn()?;
                        continue;
                    }
                    return res;
                }
                Err(_) => {
                    self.respawn()?;
                }
            }
        }
        Err(HostError::Os("rv-input did not respond".into()))
    }

    fn on_desktop_changed(&mut self) {
        WinInjector::on_desktop_changed(self);
    }

    fn release_all(&mut self) {
        WinInjector::release_all(self);
    }
}
