//! Windows input injection.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use rv_proto::{phase, InputEvent, TouchPoint};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::Pointer::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::input::{norm_to_px, px_to_virtual_norm, InputInjector};
use crate::{HostError, Rect, Result};

const MAX_CONTACTS: u32 = 10;
/// A contact is injected at most once per this interval (~330 Hz): a 240 Hz panel plus per-finger
/// packets must not turn into thousands of `WM_POINTER*` messages per second for every app.
const MIN_MOVE_INTERVAL: Duration = Duration::from_millis(3);
/// After repeated `InjectSyntheticPointerInput` failures, wait this long before trying to create
/// a new synthetic device (no create/destroy storm).
const DEVICE_RETRY_BACKOFF: Duration = Duration::from_secs(5);

struct RawInjector {
    display: Rect,
    touch_dev: Option<HSYNTHETICPOINTERDEVICE>,
    pen_dev: Option<HSYNTHETICPOINTERDEVICE>,
    /// Active touch contacts: id -> last pixel position.
    contacts: BTreeMap<u8, (i32, i32)>,
    pen_down: bool,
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
    fn new(display: Rect) -> Result<Self> {
        let (touch_dev, pen_dev) = create_pointer_devices();
        Ok(Self {
            display,
            touch_dev,
            pen_dev,
            contacts: BTreeMap::new(),
            pen_down: false,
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
        })
    }

    /// Lifts every contact that is still "down" (touch, pen, mouse-fallback finger) so Windows never
    /// believes a finger is held after the client left / the desktop changed / the app closed.
    /// Errors are ignored: the device may already belong to a gone desktop.
    fn release_all_raw(&mut self) {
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
            let _ = self.send_inputs(&[self.mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0)]);
        }
        // Lift keys still held (stuck Ctrl/Alt/Win/Shift would turn typing into shortcuts).
        let held = std::mem::take(&mut self.held_keys);
        for (sc, ext) in held {
            let mut f = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
            if ext {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            let _ = self.send_inputs(&[self.key(0, sc, f)]);
        }
    }

    /// Warn-level key diagnostic ("input: key: ..."), at most one line per 2 s.
    fn key_warn(&mut self, msg: &str) {
        let now = Instant::now();
        if self.key_log_at.map_or(false, |t| now.duration_since(t) < Duration::from_secs(2)) {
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
        if self.touch_log_at.map_or(false, |t| now.duration_since(t) < Duration::from_secs(2)) {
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

    fn send_inputs(&self, inputs: &[INPUT]) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if n as usize != inputs.len() {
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
                let move_in = self.mouse_abs(p.x, p.y, MOUSE_EVENT_FLAGS(0));
                let down_in = self.mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0);
                self.send_inputs(&[move_in, down_in])
            }
            phase::MOVE => {
                let move_in = self.mouse_abs(p.x, p.y, MOUSE_EVENT_FLAGS(0));
                self.send_inputs(&[move_in])
            }
            phase::UP | phase::CANCEL => {
                if self.fallback_touch_id == Some(p.id) {
                    self.fallback_touch_id = None;
                    let move_in = self.mouse_abs(p.x, p.y, MOUSE_EVENT_FLAGS(0));
                    let up_in = self.mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
                    self.send_inputs(&[move_in, up_in])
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
            infos.push(touch_info(p.id, flags, x, y, pressure));
            staged.push((p.id, p.phase, (x, y)));
        }
        infos.truncate(MAX_CONTACTS as usize);
        // SAFETY: valid device handle + initialised POINTER_TYPE_INFO array.
        if let Err(e) = unsafe { InjectSyntheticPointerInput(touch_dev, &infos) } {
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

    #[allow(clippy::too_many_arguments)]
    fn inject_pen(&mut self, x: u16, y: u16, pressure: u16, tilt_x: i8, tilt_y: i8, buttons: u8, ph: u8) -> Result<()> {
        let Some(pen_dev) = self.pen_dev else {
            return Ok(());
        };
        let (px, py) = self.map(x, y);
        self.pen_pos = (px, py);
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
        unsafe { InjectSyntheticPointerInput(pen_dev, &[info])? };
        if ph == phase::DOWN {
            self.pen_down = true;
        }
        Ok(())
    }

    fn inject_text(&self, s: &str) -> Result<()> {
        let mut v = Vec::new();
        let shift_scan = unsafe {
            let sc = MapVirtualKeyW(u32::from(VK_LSHIFT.0), MAPVK_VK_TO_VSC) as u16;
            if sc != 0 { sc } else { 0x2A }
        };
        for ch in s.chars() {
            let scancode_mapping: Option<(u16, bool)> = match ch {
                '\n' => {
                    let sc = unsafe { MapVirtualKeyW(u32::from(VK_RETURN.0), MAPVK_VK_TO_VSC) as u16 };
                    (sc != 0).then_some((sc, false))
                }
                '\t' => {
                    let sc = unsafe { MapVirtualKeyW(u32::from(VK_TAB.0), MAPVK_VK_TO_VSC) as u16 };
                    (sc != 0).then_some((sc, false))
                }
                '\x20'..='\x7E' => {
                    let res = unsafe { VkKeyScanW(ch as u16) };
                    if res != -1 {
                        let vk = (res & 0xFF) as u16;
                        let mods = ((res >> 8) & 0xFF) as u8;
                        if mods & !0x01 == 0 {
                            let sc = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16 };
                            (sc != 0).then_some((sc, (mods & 0x01) != 0))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((scan, need_shift)) = scancode_mapping {
                if need_shift {
                    v.push(self.key(0, shift_scan, KEYEVENTF_SCANCODE));
                }
                v.push(self.key(0, scan, KEYEVENTF_SCANCODE));
                v.push(self.key(0, scan, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP));
                if need_shift {
                    v.push(self.key(0, shift_scan, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP));
                }
            } else {
                let mut buf = [0u16; 2];
                for u in ch.encode_utf16(&mut buf).iter().copied() {
                    v.push(self.key(0, u, KEYEVENTF_UNICODE));
                    v.push(self.key(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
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
                self.send_inputs(&[self.mouse(MOUSEEVENTF_MOVE, i32::from(*dx), i32::from(*dy), 0)])
            }
            InputEvent::MouseAbs { x, y } => {
                self.send_inputs(&[self.mouse_abs(*x, *y, MOUSE_EVENT_FLAGS(0))])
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
                self.send_inputs(&[self.mouse(f, 0, 0, data)])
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
                let r = self.send_inputs(&[self.key(0, *scancode, f)]);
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
        let mut follower = crate::session_state::DesktopFollower::new(
            "input",
            Duration::from_millis(50),
            false,
        );
        // Attach to the current input desktop BEFORE calling CreateSyntheticPointerDevice
        // so this thread starts on the exact active desktop (Winlogon or Default).
        let _ = follower.poll();
        let mut raw = match RawInjector::new(display) {
            Ok(r) => r,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let _ = ready_tx.send(Ok(()));

        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(InputCmd::Inject(ev, reply)) => {
                    if follower.poll() {
                        raw.destroy_devices();
                        if !follower.force_poll() {
                            // Thread is pinned to old desktop by Win32 pointer device lock;
                            // exit so WinInjector respawns a fresh thread on the new desktop.
                            let _ = reply.send(Err(HostError::Os("desktop switched; respawning input thread".into())));
                            break;
                        }
                        raw.recreate_devices();
                    }
                    let _ = reply.send(raw.inject_raw(&ev));
                }
                Ok(InputCmd::SetDisplay(r)) => raw.set_display(r),
                Ok(InputCmd::ReleaseAll) => raw.release_all_raw(),
                Ok(InputCmd::Reattach(done)) => {
                    raw.destroy_devices();
                    let ok = follower.force_poll();
                    let _ = done.send(());
                    if !ok {
                        break;
                    }
                    raw.recreate_devices();
                }
                Ok(InputCmd::Shutdown) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if follower.poll() {
                        raw.destroy_devices();
                        if !follower.force_poll() {
                            break;
                        }
                        raw.recreate_devices();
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
        Ok(self.worker.as_ref().unwrap())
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
