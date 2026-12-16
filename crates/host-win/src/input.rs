//! Input injection from rv-proto `InputEvent`s.
//!
//! Windows: touch/pen via `InjectSyntheticPointerInput` (PT_TOUCH up to 10
//! contacts, PT_PEN), mouse/keyboard via `SendInput` (incl. KEYEVENTF_UNICODE).
//! Coordinates in events are normalised 0..=65535 over the captured display
//! and mapped onto that display's desktop rect.

use std::io::{self, Read, Write};

use rv_proto::InputEvent;

#[cfg(not(windows))]
use crate::HostError;
use crate::{Rect, Result};

/// CLI flag used to launch the lightweight user-token + `TokenUIAccess = 1` input helper process
/// on the `Default` desktop when LocalSystem injection is denied (`0x80070005` / `SendInput 0/N`).
pub const INPUT_HELPER_FLAG: &str = "--input-helper";

/// Startup ready byte written by `--input-helper` on stdout once its synthetic devices are ready.
pub const HELPER_REPLY_READY: u8 = 0x52;
/// Reply byte indicating an `Inject` command succeeded.
pub const HELPER_REPLY_OK: u8 = 0x00;
/// Reply byte indicating an `Inject` command failed.
pub const HELPER_REPLY_ERR: u8 = 0x01;

const OP_SET_DISPLAY: u8 = 1;
const OP_INJECT: u8 = 2;
const OP_RELEASE_ALL: u8 = 3;
const OP_SHUTDOWN: u8 = 4;
const OP_HEARTBEAT: u8 = 5;

/// Binary IPC message sent over stdin from the LocalSystem host worker to `--input-helper`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperMsg {
    SetDisplay(Rect),
    Inject(InputEvent),
    ReleaseAll,
    /// Re-inject held touch/pen contacts (no reply).
    Heartbeat,
    Shutdown,
}

impl HelperMsg {
    /// Encodes one framed message directly into `w` (no heap allocation for control frames).
    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        match self {
            Self::SetDisplay(r) => {
                let mut buf = [0u8; 17];
                buf[0] = OP_SET_DISPLAY;
                buf[1..5].copy_from_slice(&r.left.to_le_bytes());
                buf[5..9].copy_from_slice(&r.top.to_le_bytes());
                buf[9..13].copy_from_slice(&r.right.to_le_bytes());
                buf[13..17].copy_from_slice(&r.bottom.to_le_bytes());
                w.write_all(&buf)
            }
            Self::Inject(ev) => {
                let mut payload = Vec::with_capacity(32);
                ev.encode_payload(&mut payload)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
                let len = u16::try_from(payload.len())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "input payload too large"))?;
                let mut hdr = [0u8; 4];
                hdr[0] = OP_INJECT;
                hdr[1] = ev.sub_type();
                hdr[2..4].copy_from_slice(&len.to_le_bytes());
                w.write_all(&hdr)?;
                w.write_all(&payload)
            }
            Self::ReleaseAll => w.write_all(&[OP_RELEASE_ALL]),
            Self::Heartbeat => w.write_all(&[OP_HEARTBEAT]),
            Self::Shutdown => w.write_all(&[OP_SHUTDOWN]),
        }
    }

    /// Reads one framed message from `r`. Returns `UnexpectedEof` when the pipe closes cleanly.
    pub fn read_from<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut op = [0u8; 1];
        r.read_exact(&mut op)?;
        match op[0] {
            OP_SET_DISPLAY => {
                let mut b = [0u8; 16];
                r.read_exact(&mut b)?;
                Ok(Self::SetDisplay(Rect {
                    left: i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    top: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                    right: i32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                    bottom: i32::from_le_bytes([b[12], b[13], b[14], b[15]]),
                }))
            }
            OP_INJECT => {
                let mut hdr = [0u8; 3];
                r.read_exact(&mut hdr)?;
                let sub_type = hdr[0];
                let len = u16::from_le_bytes([hdr[1], hdr[2]]) as usize;
                let mut payload = vec![0u8; len];
                r.read_exact(&mut payload)?;
                let ev = InputEvent::decode_payload(sub_type, &payload)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                Ok(Self::Inject(ev))
            }
            OP_RELEASE_ALL => Ok(Self::ReleaseAll),
            OP_HEARTBEAT => Ok(Self::Heartbeat),
            OP_SHUTDOWN => Ok(Self::Shutdown),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown helper op {other}"),
            )),
        }
    }
}

/// Entry point for `<exe> --input-helper`: reads framed [`HelperMsg`] commands from stdin and
/// injects them using the current user's UIAccess token on the `Default` desktop.
pub fn run_input_helper() -> i32 {
    #[cfg(windows)]
    {
        crate::input_win::run_input_helper()
    }
    #[cfg(not(windows))]
    {
        1
    }
}

/// Maps a normalised 0..=65535 coordinate onto `origin + [0, size)`.
pub fn norm_to_px(v: u16, origin: i32, size: i32) -> i32 {
    if size <= 0 {
        return origin;
    }
    origin + ((v as i64 * (size as i64 - 1) + 32767) / 65535) as i32
}

/// Pixel -> 0..=65535 over a virtual-desktop span (for MOUSEEVENTF_VIRTUALDESK).
///
/// Windows maps the absolute value back as `n * size / 65536` (floor or round, depending on
/// version), so the exact inverse is `ceil(px * 65536 / size)`: both conventions then land on
/// `px`. The older `px * 65535 / (size - 1)` could land one pixel short on large spans.
pub fn px_to_virtual_norm(px: i32, vorigin: i32, vsize: i32) -> i32 {
    if vsize <= 1 {
        return 0;
    }
    let rel = ((px - vorigin) as i64).clamp(0, vsize as i64 - 1);
    ((rel * 65536 + vsize as i64 - 1) / vsize as i64).min(65535) as i32
}

/// UTF-16 code units to inject for a text event.
pub fn text_units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub trait InputInjector {
    fn inject(&mut self, ev: &InputEvent) -> Result<()>;
    fn on_desktop_changed(&mut self) {}
    /// Lifts every contact still held (touch / pen / fallback mouse button): client left, desktop changed.
    fn release_all(&mut self) {}
}

#[cfg(windows)]
pub use crate::input_win::WinInjector;

/// Non-Windows stub: records nothing, fails loudly.
#[cfg(not(windows))]
pub struct WinInjector;

#[cfg(not(windows))]
impl WinInjector {
    pub fn new(_display: Rect) -> Result<Self> {
        Err(HostError::Unsupported("input injection needs Windows"))
    }
    pub fn set_display(&mut self, _display: Rect) {}
    pub fn on_desktop_changed(&mut self) {}
    pub fn release_all(&mut self) {}
}

#[cfg(not(windows))]
impl InputInjector for WinInjector {
    fn inject(&mut self, _ev: &InputEvent) -> Result<()> {
        Err(HostError::Unsupported("input injection needs Windows"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rv_proto::{phase, TouchPoint};

    #[test]
    fn mapping() {
        assert_eq!(norm_to_px(0, 100, 2800), 100);
        assert_eq!(norm_to_px(65535, 100, 2800), 100 + 2799);
        let mid = norm_to_px(32768, 0, 1001);
        assert!((mid - 500).abs() <= 1);
        assert_eq!(px_to_virtual_norm(0, 0, 4000), 0);
        assert_eq!(px_to_virtual_norm(3999, 0, 4000), 65520); // 65520 * 4000 / 65536 = 3999.0
        assert_eq!(text_units("a\u{1F600}").len(), 3);
    }

    #[test]
    fn virtual_norm_round_trips_to_the_same_pixel() {
        for size in [800, 1366, 1920, 2560, 2800, 3840, 7680] {
            for px in 0..size {
                let n = px_to_virtual_norm(px, 0, size) as i64;
                assert!((0..=65535).contains(&n));
                let floor = n * size as i64 / 65536;
                let round = (n * size as i64 + 32768) / 65536;
                assert_eq!(floor, px as i64, "floor size={size} px={px}");
                assert_eq!(round, px as i64, "round size={size} px={px}");
            }
        }
        // negative virtual origin (monitor left of the primary)
        assert_eq!(px_to_virtual_norm(-1920, -1920, 3840), 0);
    }

    #[test]
    fn helper_msg_roundtrip() {
        let msgs = vec![
            HelperMsg::SetDisplay(Rect { left: -1920, top: 0, right: 420, bottom: 1080 }),
            HelperMsg::Inject(InputEvent::Touch {
                points: vec![TouchPoint { id: 1, phase: phase::DOWN, x: 12345, y: 54321, pressure: 40000 }],
            }),
            HelperMsg::Inject(InputEvent::Key { scancode: 0x1E, extended: false, down: true }),
            HelperMsg::Inject(InputEvent::Text("Xin chào".into())),
            HelperMsg::ReleaseAll,
            HelperMsg::Heartbeat,
            HelperMsg::Shutdown,
        ];
        let mut wire = Vec::new();
        for m in &msgs {
            m.write_to(&mut wire).unwrap();
        }
        let mut cursor = io::Cursor::new(wire);
        for expected in &msgs {
            let got = HelperMsg::read_from(&mut cursor).unwrap();
            assert_eq!(&got, expected);
        }
        assert!(HelperMsg::read_from(&mut cursor).is_err());
    }
}
