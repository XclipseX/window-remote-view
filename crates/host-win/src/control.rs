//! Machine-readable control channel for the GUI (see CONTROL_PROTOCOL.md).
//!
//! Pure data/serialisation logic, no platform dependencies, fully unit-tested.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

static JSON_MODE: AtomicBool = AtomicBool::new(false);

pub fn set_json_mode(on: bool) {
    JSON_MODE.store(on, Ordering::Relaxed);
}

pub fn json_mode() -> bool {
    JSON_MODE.load(Ordering::Relaxed)
}

/// Writes one JSON line to stdout (only used in `--json-status` mode).
pub fn emit(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// Logs to the log file (when [`crate::logfile::init`] ran). In JSON mode it
/// is a `log` event on stdout (the GUI shows and files it), otherwise a stderr line.
pub fn log(level: Level, msg: &str) {
    crate::logfile::write_line(level.as_str(), msg);
    if json_mode() {
        emit(&log_json(level, msg));
    } else {
        eprintln!("[{}] {msg}", level.as_str());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Starting,
    Waiting,
    Connecting,
    Connected,
    Streaming,
    Error,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Waiting => "waiting",
            State::Connecting => "connecting",
            State::Connected => "connected",
            State::Streaming => "streaming",
            State::Error => "error",
        }
    }
}

/// Commands accepted on stdin, one JSON object per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    SetQuality(u8),
    SetFps(u32),
    /// Idle frame-rate cap while the screen is static and there is no input (0 = off).
    SetIdleFps(u32),
    SetAudio { muted: bool, volume: u32 },
    /// Virtual microphone control (`{"cmd":"set_mic","mode":"off|auto|usb|lan","muted":false,"aec":"software|hardware|off"}`).
    SetMic {
        mode: Option<String>,
        muted: Option<bool>,
        aec: Option<String>,
    },
    SetResolution { width: u32, height: u32 },
    RequestIdr,
    RequestLog,
    NewOtp,
    /// Rebuild the virtual display from scratch for the next client Hello (forget the stale
    /// `client_mode.txt` size; the worker restarts once and SudoVDA recreates the monitor).
    ResetDisplay,
    /// Retry the USB link now (clears the LAN fallback backoff), for the
    /// device card the user clicked. `serial` is the item's `serial` (may be empty).
    Connect { serial: String },
    /// In-app benchmark control (`{"cmd":"bench","action":"start|phase|stop|cancel",...}`).
    Bench(crate::bench::BenchCmd),
    Stop,
}

fn get_u64(v: &Value, key: &str) -> Result<u64, String> {
    v.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("field `{key}` missing or not a non-negative integer"))
}

pub fn parse_command(line: &str) -> Result<Command, String> {
    let v: Value = serde_json::from_str(line.trim()).map_err(|e| format!("bad json: {e}"))?;
    let cmd = v
        .get("cmd")
        .and_then(Value::as_str)
        .ok_or("field `cmd` missing")?;
    match cmd {
        "set_quality" => {
            let q = get_u64(&v, "quality")?;
            if !(1..=100).contains(&q) {
                return Err("quality must be in 1..=100".into());
            }
            Ok(Command::SetQuality(q as u8))
        }
        "set_fps" => {
            let f = get_u64(&v, "fps")?;
            if !(1..=240).contains(&f) {
                return Err("fps must be in 1..=240".into());
            }
            Ok(Command::SetFps(f as u32))
        }
        "set_idle_fps" => {
            let f = get_u64(&v, "fps")?;
            if f > 240 {
                return Err("fps must be in 0..=240 (0 = off)".into());
            }
            Ok(Command::SetIdleFps(f as u32))
        }
        "set_audio" => {
            let muted = v.get("muted").and_then(|x| x.as_bool()).ok_or("muted must be bool")?;
            let vol = get_u64(&v, "volume")?;
            if vol > 200 {
                return Err("volume must be in 0..=200".into());
            }
            Ok(Command::SetAudio { muted, volume: vol as u32 })
        }
        "set_mic" => {
            let mode = match v.get("mode") {
                None | Some(Value::Null) => None,
                Some(x) => {
                    let s = x.as_str().ok_or("mode must be string")?;
                    if !matches!(s, "off" | "auto" | "usb" | "lan") {
                        return Err("mode must be one of off|auto|usb|lan".into());
                    }
                    Some(s.to_string())
                }
            };
            let muted = match v.get("muted") {
                None | Some(Value::Null) => None,
                Some(x) => Some(x.as_bool().ok_or("muted must be bool")?),
            };
            let aec = match v.get("aec") {
                None | Some(Value::Null) => None,
                Some(x) => {
                    let s = x.as_str().ok_or("aec must be string")?;
                    if !matches!(s, "software" | "hardware" | "off") {
                        return Err("aec must be one of software|hardware|off".into());
                    }
                    Some(s.to_string())
                }
            };
            Ok(Command::SetMic { mode, muted, aec })
        }
        "set_resolution" => {
            let (w, h) = (get_u64(&v, "width")?, get_u64(&v, "height")?);
            if (w, h) == (0, 0) {
                return Ok(Command::SetResolution { width: 0, height: 0 });
            }
            if !(16..=16384).contains(&w) || !(16..=16384).contains(&h) {
                return Err("width/height must be 0x0 (native) or in 16..=16384".into());
            }
            Ok(Command::SetResolution { width: w as u32, height: h as u32 })
        }
        "request_idr" => Ok(Command::RequestIdr),
        "request_log" => Ok(Command::RequestLog),
        "new_otp" => Ok(Command::NewOtp),
        "reset_display" => Ok(Command::ResetDisplay),
        "connect" => Ok(Command::Connect {
            serial: v.get("serial").and_then(Value::as_str).unwrap_or("").to_string(),
        }),
        "bench" => crate::bench::parse_cmd(&v).map(Command::Bench),
        "stop" => Ok(Command::Stop),
        other => Err(format!("unknown cmd `{other}`")),
    }
}

pub fn status_json(state: State, link: &str, peer: Option<&str>, otp: &str, message: &str) -> Value {
    json!({
        "event": "status",
        "state": state.as_str(),
        "link": link,
        "peer": peer,
        "otp": otp,
        "message": message,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stats {
    pub fps: f64,
    pub bitrate_kbps: u64,
    pub encode_ms: f64,
    pub rtt_ms: Option<f64>,
    pub decode_ms: Option<f64>,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    /// Frame-time metrics of frames actually sent (see `frame_stats`).
    pub frame: crate::frame_stats::FrameSummary,
}

pub fn stats_json(s: &Stats) -> Value {
    json!({
        "event": "stats",
        "fps": round1(s.fps),
        "bitrate_kbps": s.bitrate_kbps,
        "encode_ms": round2(s.encode_ms),
        "rtt_ms": s.rtt_ms.map(round1),
        "decode_ms": s.decode_ms.map(round2),
        "encoder": s.encoder,
        "width": s.width,
        "height": s.height,
        "fps_now": round1(s.frame.fps_now),
        "fps_avg": round1(s.frame.fps_avg),
        "fps_low1": round1(s.frame.fps_low1),
        "frame_ms_mean": round2(s.frame.frame_ms_mean),
        "frame_ms_std": round2(s.frame.frame_ms_std),
        "frame_ms_var": round2(s.frame.frame_ms_var),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceItem {
    pub kind: String,
    /// Friendly name when known (DeviceInfo / USB string), else "USB vvvv:pppp".
    pub name: String,
    pub serial: String,
    pub vid: u16,
    pub pid: u16,
    /// Already in Android Open Accessory mode (18D1:2D00/2D01).
    pub accessory: bool,
    /// libusb can open the device (false on Windows = WinUSB driver missing).
    pub driver_ok: bool,
    /// This device is the one currently linked to the session.
    pub connected: bool,
}

pub fn devices_json(items: &[DeviceItem]) -> Value {
    json!({
        "event": "devices",
        "items": items.iter().map(|d| json!({
            "kind": d.kind, "name": d.name, "serial": d.serial,
            "vid": d.vid, "pid": d.pid, "accessory": d.accessory,
            "driver_ok": d.driver_ok, "connected": d.connected,
        })).collect::<Vec<_>>(),
    })
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    if getrandom::getrandom(&mut b).is_ok() {
        return u64::from_le_bytes(b);
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static FALLBACK_CTR: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let c = FALLBACK_CTR.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    let mut x = nanos ^ ((std::process::id() as u64) << 32) ^ c;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Random 8-digit numeric pairing token for the USB link (AOA serial = session OTP).
pub fn random_token() -> String {
    format!("{:08}", random_u64() % 100_000_000)
}

fn user_data_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| std::path::PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("RemoteView"))
}

/// Shared data directory for host/service state (e.g. `usb_token`).
///
/// On Windows this prefers `%PROGRAMDATA%\RemoteView` (falling back to
/// `C:\ProgramData\RemoteView`) so `RemoteViewSvc` (LocalSystem) and the user
/// GUI share the same persistent pairing token; elsewhere it falls back to
/// `%APPDATA%\RemoteView` / `$XDG_CONFIG_HOME/RemoteView` / `$HOME/.config/RemoteView`.
pub fn shared_data_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("PROGRAMDATA")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"));
        Some(base.join("RemoteView"))
    }
    #[cfg(not(windows))]
    {
        user_data_dir()
    }
}

fn valid_token(t: &str) -> bool {
    t.len() == 8 && t.bytes().all(|b| b.is_ascii_digit())
}

fn read_valid_token(p: &std::path::Path) -> Option<String> {
    let s = std::fs::read_to_string(p).ok()?;
    let t = s.trim();
    valid_token(t).then(|| t.to_string())
}

fn write_token(p: &std::path::Path, token: &str) -> bool {
    if let Some(d) = p.parent() {
        if std::fs::create_dir_all(d).is_err() {
            return false;
        }
    }
    std::fs::write(p, token).is_ok()
}

fn resolve_persistent_token(
    primary: Option<&std::path::Path>,
    legacy: Option<&std::path::Path>,
) -> String {
    if let Some(p) = primary {
        if let Some(t) = read_valid_token(p) {
            return t;
        }
    }
    let distinct_legacy = legacy.filter(|l| primary != Some(*l));
    if let Some(l) = distinct_legacy {
        if let Some(t) = read_valid_token(l) {
            if let Some(p) = primary {
                let _ = write_token(p, &t);
            }
            return t;
        }
    }
    let t = random_token();
    if let Some(p) = primary {
        if write_token(p, &t) {
            return t;
        }
    }
    if let Some(l) = distinct_legacy {
        let _ = write_token(l, &t);
    }
    t
}

/// Persistent 8-digit USB pairing token (`%PROGRAMDATA%\RemoteView\usb_token` on
/// Windows, migrating any existing `%APPDATA%\RemoteView\usb_token`), generated
/// once. An accessory left in accessory mode by an earlier run keeps the same
/// AOA serial, so it still matches the session OTP. Falls back to `%APPDATA%`
/// or a random in-memory token if the file cannot be written.
pub fn persistent_token() -> String {
    let primary = shared_data_dir().map(|d| d.join("usb_token"));
    let legacy = user_data_dir().map(|d| d.join("usb_token"));
    resolve_persistent_token(primary.as_deref(), legacy.as_deref())
}

/// Windows computer name (shown to the tablet as the accessory description).
pub fn computer_name() -> String {
    for k in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    "Windows PC".into()
}

pub fn log_json(level: Level, msg: &str) -> Value {
    json!({"event": "log", "level": level.as_str(), "msg": msg})
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Random 6-digit one-time password.
pub fn random_otp() -> String {
    format!("{:06}", random_u64() % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_commands() {
        assert_eq!(parse_command(r#"{"cmd":"set_quality","quality":80}"#), Ok(Command::SetQuality(80)));
        assert_eq!(parse_command(r#"{"cmd":"set_fps","fps":60}"#), Ok(Command::SetFps(60)));
        assert_eq!(parse_command(r#"{"cmd":"set_idle_fps","fps":0}"#), Ok(Command::SetIdleFps(0)));
        assert_eq!(parse_command(r#"{"cmd":"set_idle_fps","fps":10}"#), Ok(Command::SetIdleFps(10)));
        assert!(parse_command(r#"{"cmd":"set_idle_fps","fps":241}"#).is_err());
        assert_eq!(
            parse_command(r#" {"cmd":"set_resolution","width":1920,"height":1080} "#),
            Ok(Command::SetResolution { width: 1920, height: 1080 })
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_resolution","width":0,"height":0}"#),
            Ok(Command::SetResolution { width: 0, height: 0 })
        );
        assert_eq!(parse_command(r#"{"cmd":"request_idr"}"#), Ok(Command::RequestIdr));
        assert_eq!(parse_command(r#"{"cmd":"request_log"}"#), Ok(Command::RequestLog));
        assert_eq!(parse_command(r#"{"cmd":"new_otp"}"#), Ok(Command::NewOtp));
        assert_eq!(parse_command(r#"{"cmd":"reset_display"}"#), Ok(Command::ResetDisplay));
        assert_eq!(parse_command(r#"{"cmd":"stop"}"#), Ok(Command::Stop));
        assert_eq!(parse_command(r#"{"cmd":"bench","action":"start"}"#), Ok(Command::Bench(crate::bench::BenchCmd::Start)));
        assert!(parse_command(r#"{"cmd":"bench","action":"zzz"}"#).is_err());
        assert_eq!(
            parse_command(r#"{"cmd":"connect","serial":"1-5"}"#),
            Ok(Command::Connect { serial: "1-5".into() })
        );
        assert_eq!(parse_command(r#"{"cmd":"connect"}"#), Ok(Command::Connect { serial: String::new() }));
        assert_eq!(
            parse_command(r#"{"cmd":"set_mic","mode":"auto","muted":false,"aec":"software"}"#),
            Ok(Command::SetMic {
                mode: Some("auto".into()),
                muted: Some(false),
                aec: Some("software".into()),
            })
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_mic","muted":true}"#),
            Ok(Command::SetMic {
                mode: None,
                muted: Some(true),
                aec: None,
            })
        );
        assert!(parse_command(r#"{"cmd":"set_mic","mode":"bluetooth"}"#).is_err());
        assert!(parse_command(r#"{"cmd":"set_mic","aec":"magic"}"#).is_err());
    }

    #[test]
    fn rejects_bad_commands() {
        for bad in [
            "",
            "not json",
            r#"{"cmd":"set_quality","quality":0}"#,
            r#"{"cmd":"set_quality","quality":101}"#,
            r#"{"cmd":"set_quality"}"#,
            r#"{"cmd":"set_fps","fps":0}"#,
            r#"{"cmd":"set_resolution","width":1920}"#,
            r#"{"cmd":"set_resolution","width":0,"height":1080}"#,
            r#"{"cmd":"set_resolution","width":1920,"height":0}"#,
            r#"{"cmd":"set_resolution","width":4,"height":1080}"#,
            r#"{"cmd":"set_resolution","width":20000,"height":1080}"#,
            r#"{"cmd":"explode"}"#,
            r#"{"quality":3}"#,
        ] {
            assert!(parse_command(bad).is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn status_shape() {
        let v = status_json(State::Waiting, "usb", None, "123456", "Đang chờ");
        assert_eq!(v["event"], "status");
        assert_eq!(v["state"], "waiting");
        assert_eq!(v["link"], "usb");
        assert!(v["peer"].is_null());
        assert_eq!(v["otp"], "123456");
        let line = v.to_string();
        assert!(!line.contains('\n'));
        let v = status_json(State::Streaming, "lan", Some("10.0.0.2:5000"), "000001", "x");
        assert_eq!(v["peer"], "10.0.0.2:5000");
    }

    #[test]
    fn stats_shape() {
        let s = Stats {
            fps: 59.96,
            bitrate_kbps: 14000,
            encode_ms: 2.345,
            rtt_ms: None,
            decode_ms: None,
            encoder: "mf-hevc-hw".into(),
            width: 2800,
            height: 1752,
            frame: crate::frame_stats::FrameSummary {
                fps_now: 59.96,
                fps_avg: 58.04,
                fps_low1: 41.234,
                frame_ms_mean: 17.226,
                frame_ms_std: 3.456,
                frame_ms_var: 11.944,
            },
        };
        let v = stats_json(&s);
        assert_eq!(v["fps_now"], 60.0);
        assert_eq!(v["fps_avg"], 58.0);
        assert_eq!(v["fps_low1"], 41.2);
        assert_eq!(v["frame_ms_mean"], 17.23);
        assert_eq!(v["frame_ms_std"], 3.46);
        assert_eq!(v["frame_ms_var"], 11.94);
        assert_eq!(v["event"], "stats");
        assert_eq!(v["fps"], 60.0);
        assert_eq!(v["encode_ms"], 2.35);
        assert!(v["rtt_ms"].is_null());
        assert!(v["decode_ms"].is_null());
        assert_eq!(v["encoder"], "mf-hevc-hw");
        let v = stats_json(&Stats { rtt_ms: Some(2.54), decode_ms: Some(3.456), ..s });
        assert_eq!(v["rtt_ms"], 2.5);
        assert_eq!(v["decode_ms"], 3.46);
    }

    #[test]
    fn devices_and_log_shape() {
        let v = devices_json(&[DeviceItem {
            kind: "usb".into(),
            name: "Samsung".into(),
            serial: "R5".into(),
            vid: 0x18d1,
            pid: 0x2d00,
            accessory: true,
            driver_ok: false,
            connected: false,
        }]);
        assert_eq!(v["items"][0]["kind"], "usb");
        assert_eq!(v["items"][0]["pid"], 0x2d00);
        assert_eq!(v["items"][0]["driver_ok"], false);
        assert_eq!(v["items"][0]["serial"], "R5");
        assert_eq!(devices_json(&[])["items"].as_array().unwrap().len(), 0);
        let v = log_json(Level::Warn, "hi \"there\"\n");
        assert_eq!(v["level"], "warn");
        assert!(!v.to_string().contains('\n'));
    }

    #[test]
    fn token_is_eight_digits() {
        for _ in 0..50 {
            let t = random_token();
            assert_eq!(t.len(), 8);
            assert!(t.bytes().all(|b| b.is_ascii_digit()));
        }
        assert!(!computer_name().is_empty());
    }

    #[test]
    fn otp_is_six_digits() {
        for _ in 0..50 {
            let o = random_otp();
            assert_eq!(o.len(), 6);
            assert!(o.bytes().all(|b| b.is_ascii_digit()));
        }
    }

    #[test]
    fn persistent_token_resolution_and_migration() {
        let root = std::env::temp_dir().join(format!("rv-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let primary = root.join("programdata").join("RemoteView").join("usb_token");
        let legacy = root.join("appdata").join("RemoteView").join("usb_token");

        // 1. Legacy exists, primary absent -> migrates legacy token into primary.
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "12345678\n").unwrap();
        let got = resolve_persistent_token(Some(&primary), Some(&legacy));
        assert_eq!(got, "12345678");
        assert_eq!(std::fs::read_to_string(&primary).unwrap().trim(), "12345678");

        // 2. Primary takes precedence over legacy once present.
        std::fs::write(&primary, "87654321").unwrap();
        let got = resolve_persistent_token(Some(&primary), Some(&legacy));
        assert_eq!(got, "87654321");

        // 3. Neither exists -> generates 8-digit token and writes to primary.
        let _ = std::fs::remove_file(&primary);
        let _ = std::fs::remove_file(&legacy);
        let generated = resolve_persistent_token(Some(&primary), Some(&legacy));
        assert!(valid_token(&generated));
        assert_eq!(std::fs::read_to_string(&primary).unwrap().trim(), generated);
        assert!(!legacy.exists());

        // 4. Primary unwritable (parent is a regular file) -> falls back to legacy.
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let blocker = root.join("not_a_dir");
        std::fs::write(&blocker, b"file").unwrap();
        let unwritable_primary = blocker.join("RemoteView").join("usb_token");
        let fallback_legacy = root.join("appdata").join("RemoteView").join("usb_token");
        let fell_back = resolve_persistent_token(Some(&unwritable_primary), Some(&fallback_legacy));
        assert!(valid_token(&fell_back));
        assert_eq!(std::fs::read_to_string(&fallback_legacy).unwrap().trim(), fell_back);

        let _ = std::fs::remove_dir_all(&root);
    }
}
