//! Protocol pieces shared by the RemoteView Windows service (`RemoteView.exe --service`, runs the
//! host engine as LocalSystem so the lock screen can be captured / controlled) and its client
//! (the GUI). Everything here is platform independent and unit-tested; the Win32 side (service
//! control manager, named pipe, `CreateProcessAsUserW`) lives in `apps/win-ui/src/service.rs`.
//!
//! Wire format on the named pipe `\\.\pipe\RemoteViewSvc` (see `CONTROL_PROTOCOL.md`):
//! the client's first line is `{"op":"spawn","args":[...]}`; after that the pipe is a transparent
//! relay of the worker's stdout lines (service -> client) and stdin lines (client -> service).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

/// Windows service name (`sc query RemoteViewSvc`).
pub const SERVICE_NAME: &str = "RemoteViewSvc";
/// Name shown in `services.msc`.
pub const SERVICE_DISPLAY: &str = "RemoteView Service";
/// Named pipe the GUI connects to.
pub const PIPE_NAME: &str = r"\\.\pipe\RemoteViewSvc";
/// Pipe ACL: SYSTEM and Administrators full control, interactive users read/write only.
pub const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";
/// Longest accepted line from the client before the spawn request (bytes).
pub const MAX_SPAWN_LINE: usize = 16 * 1024;
/// How long the service waits for the spawn line after a client connects.
pub const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Grace period after `{"cmd":"stop"}` before the worker is terminated.
pub const STOP_GRACE: Duration = Duration::from_secs(3);

/// Flags without a value that the service lets through.
const FLAGS: &[&str] = &["--both", "--usb", "--adb", "--lan", "--json-status", "--audio-mute"];
/// Flags with exactly one value.
const VALUE_FLAGS: &[&str] = &[
    "--display", "--mode", "--fps", "--idle-fps", "--width", "--height", "--quality", "--codec", "--encoder",
    "--bitrate-mbps", "--otp", "--monitor", "--audio-device", "--audio-volume",
];

fn digits(v: &str, max_len: usize) -> bool {
    !v.is_empty() && v.len() <= max_len && v.bytes().all(|b| b.is_ascii_digit())
}

/// GDI output name such as `\\.\DISPLAY1` (never an arbitrary path).
fn gdi_name(v: &str) -> bool {
    v.strip_prefix(r"\\.\").is_some_and(|r| (1..=32).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

fn audio_id_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'{' | b'}' | b'.' | b'-' | b'_'))
}

fn value_ok(flag: &str, v: &str) -> bool {
    match flag {
        "--display" => matches!(v, "extend" | "mirror" | "virtual"),
        "--codec" => matches!(v, "auto" | "hevc" | "h265" | "h264"),
        "--encoder" => matches!(v, "auto" | "hw" | "sw"),
        "--fps" | "--idle-fps" | "--width" | "--height" | "--quality" | "--bitrate-mbps" => digits(v, 6),
        "--audio-volume" => digits(v, 3) && v.parse::<u32>().is_ok_and(|n| n <= 200),
        "--audio-device" => audio_id_ok(v),
        "--otp" => (6..=9).contains(&v.len()) && digits(v, 9),
        "--mode" => v.len() <= 24 && v.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'x' | b'X' | b'@')) && crate::vdisplay::DisplayMode::parse(v).is_some(),
        "--monitor" => gdi_name(v),
        _ => false,
    }
}

/// Allow-list check of the worker arguments the client asked for. Only engine flags with
/// well-formed values pass (no paths, no `--host-path`, no `--bind`, `--list`, `--scan-all`, ...);
/// the engine's own parser must accept them too. `--json-status` is always present in the result.
pub fn validate_worker_args(args: &[String]) -> Result<Vec<String>, String> {
    if args.len() > 40 {
        return Err("too many arguments".into());
    }
    let mut kept: Vec<String> = Vec::with_capacity(args.len() + 1);
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if FLAGS.contains(&a.as_str()) {
            kept.push(a.clone());
            continue;
        }
        if VALUE_FLAGS.contains(&a.as_str()) {
            let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
            if !value_ok(a, v) {
                return Err(format!("bad value for {a}"));
            }
            kept.push(a.clone());
            kept.push(v.clone());
            continue;
        }
        // Unknown / not allowed (newer GUI flag, or a dangerous one such as --host-path): drop it
        // and a value that follows instead of rejecting the whole spawn, so version skew between
        // GUI and service never leaves the user without a worker. Nothing dropped ever reaches the engine.
        let mut dropped: String = a.chars().take(40).collect();
        if a.starts_with('-') && it.peek().is_some_and(|n| !n.starts_with('-')) {
            it.next();
            dropped.push_str(" <giá trị>");
        }
        rv_host_win_log_warn(&format!("argument not allowed, bỏ qua: {dropped}"));
    }
    if !kept.iter().any(|a| a == "--json-status") {
        kept.push("--json-status".into());
    }
    crate::engine::check_args(&kept)?;
    Ok(kept)
}

fn rv_host_win_log_warn(msg: &str) {
    crate::logfile::write_line("warn", &format!("service: {msg}"));
}

/// The client's first line (legacy spawn — restarts worker if args differ or stopped).
pub fn spawn_line(args: &[String]) -> String {
    let mut s = serde_json::json!({ "op": "spawn", "args": args }).to_string();
    s.push('\n');
    s
}

/// First line sent by a GUI attaching to the always-on daemon worker: if a worker
/// is already running with matching `args` (or actively streaming), the service attaches
/// seamlessly with zero disconnect and replays cached state; otherwise it starts/updates it.
pub fn attach_line(args: &[String]) -> String {
    let mut s = serde_json::json!({ "op": "attach", "args": args }).to_string();
    s.push('\n');
    s
}

/// Explicit user request to stop the daemon's worker (closing the GUI without this
/// merely detaches so the tablet display keeps running uninterrupted).
pub fn stop_sharing_line() -> String {
    "{\"op\":\"stop_sharing\"}\n".to_string()
}

/// In-band maintenance request sent by the GUI on the attached pipe (a line with an `"op"` key
/// instead of `"cmd"`). The service consumes it and never forwards it to the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceOp {
    /// Reinstall SudoVDA from the driver files embedded in the service's own exe (SYSTEM, no UAC);
    /// `build` is the GUI's commit sha, used to decide whether the service should self-update.
    ReinstallDriver { build: Option<String> },
    /// Only self-update the service to the latest build (no driver work, no worker restart unless a
    /// new exe was actually installed). Sent by a GUI that sees a different host build.
    UpdateService { build: Option<String> },
}

/// `{"op":"update_service","build":"<sha>"}` line (with trailing newline).
pub fn update_service_line(build: &str) -> String {
    let mut s = serde_json::json!({ "op": "update_service", "build": build }).to_string();
    s.push('\n');
    s
}

/// `{"op":"reinstall_driver","build":"<sha>"}` line (with trailing newline).
pub fn reinstall_driver_line(build: &str) -> String {
    let mut s = serde_json::json!({ "op": "reinstall_driver", "build": build }).to_string();
    s.push('\n');
    s
}

fn parse_service_op(line: &str) -> Option<ServiceOp> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let op = v.get("op")?.as_str()?;
    let build = v
        .get("build")
        .and_then(|b| b.as_str())
        .filter(|b| (7..=40).contains(&b.len()) && b.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    match op {
        "reinstall_driver" => Some(ServiceOp::ReinstallDriver { build }),
        "update_service" => Some(ServiceOp::UpdateService { build }),
        _ => None,
    }
}

/// Removes every complete `{"op":...}` maintenance line from `buf` (leaving worker commands and any
/// partial trailing line untouched) and returns the parsed operations.
pub fn extract_service_ops(buf: &mut Vec<u8>) -> Vec<ServiceOp> {
    let mut ops = Vec::new();
    let mut kept = Vec::with_capacity(buf.len());
    let mut start = 0;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let end = start + rel + 1;
        let line = &buf[start..end];
        match std::str::from_utf8(line).ok().and_then(parse_service_op) {
            Some(op) => ops.push(op),
            None => kept.extend_from_slice(line),
        }
        start = end;
    }
    kept.extend_from_slice(&buf[start..]);
    *buf = kept;
    ops
}

/// First-line operation sent by a GUI client over `\\.\pipe\RemoteViewSvc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientOp {
    /// Attach to running daemon worker (or start/reconfigure with `args`).
    Attach(Vec<String>),
    /// Legacy spawn op (starts/reconfigures with `args` and attaches).
    Spawn(Vec<String>),
    /// Explicitly stop the daemon's running worker.
    StopSharing,
}

/// Parses + validates the first line from a pipe client.
pub fn parse_client_op(line: &str) -> Result<ClientOp, String> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).map_err(|e| format!("bad op line: {e}"))?;
    let op = v.get("op").and_then(|o| o.as_str()).ok_or("missing op field")?;
    match op {
        "stop_sharing" => Ok(ClientOp::StopSharing),
        "attach" | "spawn" => {
            let arr = v.get("args").and_then(|a| a.as_array()).ok_or("args must be an array")?;
            let args: Vec<String> = arr
                .iter()
                .map(|x| x.as_str().map(str::to_string).ok_or("args must be strings"))
                .collect::<Result<_, _>>()?;
            let validated = validate_worker_args(&args)?;
            if op == "attach" {
                Ok(ClientOp::Attach(validated))
            } else {
                Ok(ClientOp::Spawn(validated))
            }
        }
        _ => Err(format!("unsupported op: {op}")),
    }
}

/// Parses + validates the first line from the client; returns the worker arguments.
pub fn parse_spawn_line(line: &str) -> Result<Vec<String>, String> {
    match parse_client_op(line)? {
        ClientOp::Spawn(args) => Ok(args),
        _ => Err("first line must be {\"op\":\"spawn\",\"args\":[...]}".into()),
    }
}

/// Machine-wide boot configuration persisted in `%ProgramData%\RemoteView\service_config.json`
/// so `RemoteViewSvc` can launch the host worker autonomously at Windows boot (Winlogon)
/// before any user signs in or opens the GUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceBootConfig {
    /// Whether `RemoteViewSvc` automatically runs the host worker at boot/login.
    pub enabled: bool,
    /// Validated `rv-host` CLI flags to pass to `--host-worker`.
    pub args: Vec<String>,
}

impl Default for ServiceBootConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            args: default_boot_args(),
        }
    }
}

/// Default plug-and-play virtual display arguments for boot-time Winlogon streaming:
/// USB and Wi-Fi/LAN at the same time (`--both`, ADR-0008).
///
/// MUST stay identical (same flags, same order) to the GUI's `Config::default().host_args()`
/// (test `default_boot_args_equal_gui_defaults` in `apps/win-ui/src/config.rs`): a boot worker that
/// started from these defaults then behaves exactly like one the GUI starts with default settings.
pub fn default_boot_args() -> Vec<String> {
    [
        "--both",
        "--fps",
        "120",
        "--idle-fps",
        "10",
        "--quality",
        "85",
        "--codec",
        "auto",
        "--encoder",
        "auto",
        "--display",
        "virtual",
        "--audio-volume",
        "100",
        "--json-status",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Settings of a worker that can be changed while it runs (control commands `set_*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSettings {
    pub fps: u32,
    pub idle_fps: u32,
    pub quality: u32,
    pub width: u32,
    pub height: u32,
    pub volume: u32,
    pub muted: bool,
}

const LIVE_VALUE_FLAGS: &[&str] = &["--fps", "--idle-fps", "--quality", "--width", "--height", "--audio-volume"];

impl LiveSettings {
    /// Effective live settings of a worker started with `args` (engine defaults when absent).
    pub fn from_args(args: &[String]) -> Self {
        let mut s = Self {
            fps: 60,
            idle_fps: 10,
            quality: rv_session::DEFAULT_QUALITY as u32,
            width: 0,
            height: 0,
            volume: 100,
            muted: false,
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let dst = match a.as_str() {
                "--fps" => &mut s.fps,
                "--idle-fps" => &mut s.idle_fps,
                "--quality" => &mut s.quality,
                "--width" => &mut s.width,
                "--height" => &mut s.height,
                "--audio-volume" => &mut s.volume,
                "--audio-mute" => {
                    s.muted = true;
                    continue;
                }
                _ => continue,
            };
            if let Some(n) = it.next().and_then(|v| v.parse().ok()) {
                *dst = n;
            }
        }
        s
    }

    /// `set_*` command lines (with trailing newline) that apply every live setting to a running worker.
    pub fn commands(&self) -> Vec<String> {
        vec![
            format!("{{\"cmd\":\"set_quality\",\"quality\":{}}}\n", self.quality.clamp(1, 100)),
            format!("{{\"cmd\":\"set_fps\",\"fps\":{}}}\n", self.fps.clamp(1, 240)),
            format!("{{\"cmd\":\"set_idle_fps\",\"fps\":{}}}\n", self.idle_fps.min(240)),
            format!("{{\"cmd\":\"set_resolution\",\"width\":{},\"height\":{}}}\n", self.width, self.height),
            format!("{{\"cmd\":\"set_audio\",\"muted\":{},\"volume\":{}}}\n", self.muted, self.volume.min(200)),
        ]
    }

    /// One log fragment: "fps=120 idle_fps=10 quality=85 ..." (used by the "settings:" start-up log).
    pub fn describe(&self) -> String {
        let res = if self.width == 0 && self.height == 0 {
            "device".to_string()
        } else {
            format!("{}x{}", self.width, self.height)
        };
        format!(
            "fps={} idle_fps={} quality={} resolution={res} audio_volume={} audio_muted={}",
            self.fps, self.idle_fps, self.quality, self.volume, self.muted
        )
    }
}

/// Args minus the live-changeable ones, as a sorted list of `(flag, value)` groups, so two arg
/// lists compare equal regardless of order when only live settings differ.
fn non_live_groups(args: &[String]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if LIVE_VALUE_FLAGS.contains(&a.as_str()) {
            it.next();
        } else if a == "--audio-mute" {
            // live
        } else if VALUE_FLAGS.contains(&a.as_str()) {
            out.push((a.clone(), it.next().cloned()));
        } else {
            out.push((a.clone(), None));
        }
    }
    out.sort();
    out
}

/// When `old` and `new` worker args differ ONLY in live-changeable settings, returns the `set_*`
/// command lines that turn the running worker into `new` (empty = identical); `None` = a restart is
/// needed (mode, display, codec, encoder, monitor, audio device... differ).
pub fn live_update_commands(old: &[String], new: &[String]) -> Option<Vec<String>> {
    if non_live_groups(old) != non_live_groups(new) {
        return None;
    }
    let (o, n) = (LiveSettings::from_args(old), LiveSettings::from_args(new));
    if o == n {
        return Some(Vec::new());
    }
    Some(n.commands())
}

fn set_value(args: &mut Vec<String>, flag: &str, val: String) {
    if let Some(i) = args.iter().position(|a| a == flag) {
        if i + 1 < args.len() {
            args[i + 1] = val;
        } else {
            args.push(val);
        }
    } else {
        args.push(flag.to_string());
        args.push(val);
    }
}

/// Folds a live control command line (`set_quality`, `set_fps`, `set_idle_fps`, `set_resolution`,
/// `set_audio`) into the worker `args`, so the persisted boot config follows every live change.
/// Returns true when `args` changed.
pub fn apply_live_command(args: &mut Vec<String>, line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else { return false };
    let Some(cmd) = v.get("cmd").and_then(|c| c.as_str()) else { return false };
    let before = args.clone();
    let num = |k: &str| v.get(k).and_then(|x| x.as_u64());
    match cmd {
        "set_quality" => {
            if let Some(q) = num("quality").filter(|q| (1..=100).contains(q)) {
                set_value(args, "--quality", q.to_string());
            }
        }
        "set_fps" => {
            if let Some(f) = num("fps").filter(|f| (1..=240).contains(f)) {
                set_value(args, "--fps", f.to_string());
            }
        }
        "set_idle_fps" => {
            if let Some(f) = num("fps").filter(|f| *f <= 240) {
                set_value(args, "--idle-fps", f.to_string());
            }
        }
        "set_resolution" => {
            if let (Some(w), Some(h)) = (num("width"), num("height")) {
                if (w, h) == (0, 0) {
                    let mut i = 0;
                    while i < args.len() {
                        if args[i] == "--width" || args[i] == "--height" {
                            args.drain(i..(i + 2).min(args.len()));
                        } else {
                            i += 1;
                        }
                    }
                } else if (16..=16384).contains(&w) && (16..=16384).contains(&h) {
                    set_value(args, "--width", w.to_string());
                    set_value(args, "--height", h.to_string());
                }
            }
        }
        "set_audio" => {
            if let (Some(muted), Some(vol)) = (v.get("muted").and_then(|x| x.as_bool()), num("volume")) {
                if vol <= 200 {
                    set_value(args, "--audio-volume", vol.to_string());
                    args.retain(|a| a != "--audio-mute");
                    if muted {
                        args.push("--audio-mute".into());
                    }
                }
            }
        }
        _ => {}
    }
    *args != before
}

impl ServiceBootConfig {
    /// Loads and validates `service_config.json`, falling back to defaults if missing or corrupt.
    pub fn load_from(path: &std::path::Path) -> Self {
        Self::load_with_source(path).0
    }

    /// Like [`Self::load_from`], also telling where the settings came from (for the start-up log).
    pub fn load_with_source(path: &std::path::Path) -> (Self, &'static str) {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return (Self::default(), "default_boot_args (service_config.json missing)");
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return (Self::default(), "default_boot_args (service_config.json corrupt)");
        };
        let enabled = v.get("enabled").and_then(|b| b.as_bool()).unwrap_or(true);
        let parsed_args = v.get("args").and_then(|a| a.as_array()).and_then(|arr| {
            arr.iter()
                .map(|x| x.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
        });
        let mut source = "service_config.json";
        let mut args = parsed_args
            .and_then(|a| validate_worker_args(&a).ok())
            .unwrap_or_else(|| {
                source = "default_boot_args (service_config.json args invalid)";
                default_boot_args()
            });
        if !args.iter().any(|a| a == "--both") {
            for a in &mut args {
                if a == "--usb" {
                    *a = "--both".into();
                }
            }
        }
        (Self { enabled, args }, source)
    }

    /// Saves `service_config.json` (best effort).
    pub fn save_to(&self, path: &std::path::Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "enabled": self.enabled,
            "args": self.args,
        }))
        .map_err(io::Error::other)?;
        std::fs::write(path, body)
    }
}

/// Rolling cache of the running worker's latest JSON-line events (`status`, `devices`,
/// `stats`, and recent `log` lines) so a GUI attaching mid-stream immediately displays
/// live state without restarting the worker.
#[derive(Debug, Default)]
pub struct EventCache {
    status: Option<Vec<u8>>,
    devices: Option<Vec<u8>>,
    stats: Option<Vec<u8>>,
    logs: std::collections::VecDeque<Vec<u8>>,
}

impl EventCache {
    const MAX_LOGS: usize = 40;

    /// Records one complete `\n`-terminated stdout line from the worker.
    pub fn record(&mut self, line: &[u8]) {
        let Ok(s) = std::str::from_utf8(line) else { return };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(s.trim()) else { return };
        match v.get("event").and_then(|e| e.as_str()) {
            Some("status") => self.status = Some(line.to_vec()),
            Some("devices") => self.devices = Some(line.to_vec()),
            Some("stats") => self.stats = Some(line.to_vec()),
            Some("log") => {
                if self.logs.len() >= Self::MAX_LOGS {
                    self.logs.pop_front();
                }
                self.logs.push_back(line.to_vec());
            }
            _ => {}
        }
    }

    /// Returns cached state lines to replay to a newly attached GUI client.
    pub fn snapshot(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::with_capacity(self.logs.len() + 3);
        for l in &self.logs {
            out.push(l.clone());
        }
        if let Some(d) = &self.devices {
            out.push(d.clone());
        }
        if let Some(s) = &self.status {
            out.push(s.clone());
        }
        if let Some(st) = &self.stats {
            out.push(st.clone());
        }
        out
    }

    /// Clears cached events (e.g. when the worker is stopped or respawned).
    pub fn clear(&mut self) {
        self.status = None;
        self.devices = None;
        self.stats = None;
        self.logs.clear();
    }
}

/// Collects bytes from `rx` until the first `\n`. Returns the line (without the newline) and any
/// bytes received after it. Errors on timeout, disconnect or an over-long line.
pub fn read_first_line(rx: &Receiver<Vec<u8>>, timeout: Duration) -> Result<(String, Vec<u8>), String> {
    let deadline = Instant::now() + timeout;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            let rest = buf.split_off(i + 1);
            buf.pop();
            let line = String::from_utf8(buf).map_err(|_| "spawn line is not UTF-8".to_string())?;
            return Ok((line, rest));
        }
        if buf.len() > MAX_SPAWN_LINE {
            return Err("spawn line too long".into());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => buf.extend_from_slice(&chunk),
            Err(RecvTimeoutError::Timeout) => return Err("timed out waiting for the spawn line".into()),
            Err(RecvTimeoutError::Disconnected) => return Err("client disconnected before the spawn line".into()),
        }
    }
}

// --------------------------------------------------------------------------
// pipe pump
// --------------------------------------------------------------------------

/// One end of a duplex byte pipe, driven from a single thread. Reads are only issued when
/// [`available`](Self::available) says there is data, so a thread never blocks in `read` while
/// it also has something to write (a synchronous Win32 pipe handle serialises read and write,
/// so a blocked read would stall the other direction).
pub trait RawPipe {
    /// Bytes ready to read now. `Err(BrokenPipe)` when the peer is gone.
    fn available(&mut self) -> io::Result<usize>;
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
}

/// Relays between a pipe and two in-process channels until the peer disconnects (`Err`), `stop`
/// is set, `incoming` has no receiver left, or `outgoing` has no sender left and is drained
/// (`Ok`; the peer should then be told by closing the pipe).
pub fn pump<P: RawPipe>(pipe: &mut P, outgoing: &Receiver<Vec<u8>>, incoming: &Sender<Vec<u8>>, stop: &AtomicBool) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut busy = false;
        let n = pipe.available()?;
        if n > 0 {
            let want = n.min(buf.len());
            let got = pipe.read(&mut buf[..want])?;
            if got == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if incoming.send(buf[..got].to_vec()).is_err() {
                return Ok(());
            }
            busy = true;
        }
        loop {
            match outgoing.try_recv() {
                Ok(data) => {
                    pipe.write_all(&data)?;
                    busy = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if !busy {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// `Read` over a channel of byte chunks (EOF when the sender is dropped).
pub struct ChanReader {
    rx: Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl ChanReader {
    pub fn new(rx: Receiver<Vec<u8>>) -> Self {
        Self { rx, cur: Vec::new(), pos: 0 }
    }
}

impl io::Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.recv() {
                Ok(c) => (self.cur, self.pos) = (c, 0),
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.cur.len() - self.pos);
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// `Write` into a channel of byte chunks (each `write` is one chunk).
pub struct ChanWriter(pub Sender<Vec<u8>>);

impl io::Write for ChanWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.send(data.to_vec()).map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn sv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn live_settings_roundtrip_and_diff() {
        let base = default_boot_args();
        assert_eq!(live_update_commands(&base, &base), Some(vec![]));
        let mut changed = base.clone();
        assert!(apply_live_command(&mut changed, r#"{"cmd":"set_quality","quality":70}"#));
        assert!(apply_live_command(&mut changed, r#"{"cmd":"set_idle_fps","fps":0}"#));
        assert!(!apply_live_command(&mut changed, r#"{"cmd":"set_idle_fps","fps":0}"#));
        assert!(apply_live_command(&mut changed, r#"{"cmd":"set_resolution","width":2560,"height":1600}"#));
        assert!(apply_live_command(&mut changed, r#"{"cmd":"set_audio","muted":true,"volume":50}"#));
        let l = LiveSettings::from_args(&changed);
        assert_eq!((l.quality, l.idle_fps, l.width, l.height, l.volume, l.muted), (70, 0, 2560, 1600, 50, true));
        assert!(validate_worker_args(&changed).is_ok());
        let cmds = live_update_commands(&base, &changed).expect("live only");
        assert_eq!(cmds.len(), 5);
        assert!(apply_live_command(&mut changed, r#"{"cmd":"set_resolution","width":0,"height":0}"#));
        assert_eq!(LiveSettings::from_args(&changed).width, 0);
        // Non-live difference (display) needs a restart.
        let mut other = base.clone();
        let i = other.iter().position(|a| a == "virtual").unwrap();
        other[i] = "mirror".into();
        assert_eq!(live_update_commands(&base, &other), None);
        assert_eq!(live_update_commands(&sv(&["--usb"]), &sv(&["--both"])), None);
    }

    #[test]
    fn boot_config_source_is_reported() {
        let dir = std::env::temp_dir().join(format!("rv-src-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("service_config.json");
        let _ = std::fs::remove_file(&p);
        assert!(ServiceBootConfig::load_with_source(&p).1.starts_with("default_boot_args"));
        ServiceBootConfig { enabled: true, args: sv(&["--both", "--fps", "90", "--json-status"]) }.save_to(&p).unwrap();
        let (c, src) = ServiceBootConfig::load_with_source(&p);
        assert_eq!(src, "service_config.json");
        assert_eq!(LiveSettings::from_args(&c.args).fps, 90);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_ops_are_extracted_and_commands_kept() {
        let mut buf = format!("{{\"cmd\":\"request_idr\"}}\n{}{{\"cmd\":\"set_f", reinstall_driver_line("A1b2c3d4e5")).into_bytes();
        let ops = extract_service_ops(&mut buf);
        assert_eq!(ops, vec![ServiceOp::ReinstallDriver { build: Some("a1b2c3d4e5".into()) }]);
        assert_eq!(String::from_utf8(buf).unwrap(), "{\"cmd\":\"request_idr\"}\n{\"cmd\":\"set_f");
        let mut bad = reinstall_driver_line("not-hex!").into_bytes();
        assert_eq!(extract_service_ops(&mut bad), vec![ServiceOp::ReinstallDriver { build: None }]);
        let mut up = format!("{}{{\"cmd\":\"stop\"}}\n", update_service_line("A1b2c3d4e5")).into_bytes();
        assert_eq!(extract_service_ops(&mut up), vec![ServiceOp::UpdateService { build: Some("a1b2c3d4e5".into()) }]);
        assert_eq!(up, b"{\"cmd\":\"stop\"}\n");
        assert!(bad.is_empty());
    }

    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn gui_args_pass() {
        let a = v(&["--usb", "--width", "1920", "--height", "1080", "--fps", "60", "--quality", "80", "--codec", "auto", "--encoder", "auto", "--display", "virtual", "--monitor", r"\\.\DISPLAY2", "--json-status"]);
        assert_eq!(validate_worker_args(&a).unwrap(), a);
    }

    #[test]
    fn json_status_is_forced() {
        let out = validate_worker_args(&v(&["--lan"])).unwrap();
        assert_eq!(out, v(&["--lan", "--json-status"]));
    }

    #[test]
    fn drops_dangerous_or_unknown_flags() {
        for bad in [
            v(&["--host-path", r"C:\evil.exe"]),
            v(&["--host-worker"]),
            v(&["--bind", "0.0.0.0:1"]),
            v(&["--list"]),
            v(&["--scan-all"]),
            v(&["-h"]),
            v(&[r"C:\Windows\System32\cmd.exe"]),
            v(&["--output", "1"]),
            v(&["--future-flag", "9"]),
        ] {
            assert_eq!(validate_worker_args(&bad).unwrap(), v(&["--json-status"]), "should drop {bad:?}");
        }
        assert_eq!(validate_worker_args(&v(&["--usb", "--future", "x", "--fps", "30"])).unwrap(), v(&["--usb", "--fps", "30", "--json-status"]));
    }

    #[test]
    fn rejects_bad_values() {
        for bad in [
            v(&["--monitor", r"C:\x"]),
            v(&["--monitor", r"\\.\..\evil"]),
            v(&["--monitor"]),
            v(&["--otp", "12ab56"]),
            v(&["--otp", "123"]),
            v(&["--fps", "-1"]),
            v(&["--codec", "x264"]),
            v(&["--display", "../etc"]),
            v(&["--mode", "1920x1080;calc"]),
        ] {
            assert!(validate_worker_args(&bad).is_err(), "should reject {bad:?}");
        }
        // values the engine itself rejects
        assert!(validate_worker_args(&v(&["--fps", "0"])).is_err());
        assert!(validate_worker_args(&v(&["--width", "100"])).is_err());
        assert!(validate_worker_args(&vec!["--usb".to_string(); 41]).is_err());
    }

    #[test]
    fn spawn_line_roundtrip_and_errors() {
        let args = v(&["--usb", "--fps", "30", "--json-status"]);
        let line = spawn_line(&args);
        assert!(line.ends_with('\n'));
        assert_eq!(parse_spawn_line(&line).unwrap(), args);
        assert_eq!(parse_spawn_line(r#"{"op":"spawn","args":["--lan"]}"#).unwrap(), v(&["--lan", "--json-status"]));
        assert!(parse_spawn_line("not json").is_err());
        assert!(parse_spawn_line(r#"{"op":"run","args":[]}"#).is_err());
        assert!(parse_spawn_line(r#"{"op":"spawn"}"#).is_err());
        assert!(parse_spawn_line(r#"{"op":"spawn","args":[1]}"#).is_err());
        // Unknown / dangerous flags (and their value) are dropped, not rejected.
        assert_eq!(
            parse_spawn_line(r#"{"op":"spawn","args":["--host-path","x","--lan"]}"#).unwrap(),
            v(&["--lan", "--json-status"])
        );
        assert_eq!(
            parse_spawn_line(r#"{"op":"spawn","args":["--lan","--future-flag"]}"#).unwrap(),
            v(&["--lan", "--json-status"])
        );
        // Known flags with bad values still error.
        assert!(parse_spawn_line(r#"{"op":"spawn","args":["--fps","abc"]}"#).is_err());
        assert!(parse_spawn_line(r#"{"op":"spawn","args":["--fps"]}"#).is_err());
    }

    #[test]
    fn first_line_splits_chunks() {
        let (tx, rx) = channel();
        tx.send(b"{\"op\":\"sp".to_vec()).unwrap();
        tx.send(b"awn\"}\n{\"cmd\":\"stop\"}\n".to_vec()).unwrap();
        let (l, rest) = read_first_line(&rx, Duration::from_secs(1)).unwrap();
        assert_eq!(l, r#"{"op":"spawn"}"#);
        assert_eq!(rest, b"{\"cmd\":\"stop\"}\n");
        let (tx2, rx2) = channel::<Vec<u8>>();
        assert!(read_first_line(&rx2, Duration::from_millis(30)).is_err());
        drop(tx2);
        assert!(read_first_line(&rx2, Duration::from_millis(30)).is_err());
        let (tx3, rx3) = channel();
        tx3.send(vec![b'a'; MAX_SPAWN_LINE + 1]).unwrap();
        assert!(read_first_line(&rx3, Duration::from_millis(30)).is_err());
    }

    /// In-memory pipe end for the pump tests.
    struct Mem {
        inbox: Arc<Mutex<VecDeque<u8>>>,
        written: Arc<Mutex<Vec<u8>>>,
        closed: Arc<AtomicBool>,
    }
    impl RawPipe for Mem {
        fn available(&mut self) -> io::Result<usize> {
            let n = self.inbox.lock().unwrap().len();
            if n == 0 && self.closed.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(n)
        }
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut q = self.inbox.lock().unwrap();
            let n = buf.len().min(q.len());
            for b in buf.iter_mut().take(n) {
                *b = q.pop_front().unwrap();
            }
            Ok(n)
        }
        fn write_all(&mut self, d: &[u8]) -> io::Result<()> {
            self.written.lock().unwrap().extend_from_slice(d);
            Ok(())
        }
    }

    #[test]
    fn pump_relays_both_ways_and_ends_on_disconnect() {
        let inbox = Arc::new(Mutex::new(VecDeque::new()));
        let written = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let mut mem = Mem { inbox: inbox.clone(), written: written.clone(), closed: closed.clone() };
        let (otx, orx) = channel::<Vec<u8>>();
        let (itx, irx) = channel::<Vec<u8>>();
        let h = std::thread::spawn(move || pump(&mut mem, &orx, &itx, &AtomicBool::new(false)));
        inbox.lock().unwrap().extend(b"hello\nworld\n");
        let mut rd = BufReader::new(ChanReader::new(irx));
        let mut l = String::new();
        rd.read_line(&mut l).unwrap();
        assert_eq!(l, "hello\n");
        l.clear();
        rd.read_line(&mut l).unwrap();
        assert_eq!(l, "world\n");
        let mut w = ChanWriter(otx);
        w.write_all(b"{\"event\":1}\n").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(&*written.lock().unwrap(), b"{\"event\":1}\n");
        closed.store(true, Ordering::SeqCst);
        assert!(h.join().unwrap().is_err()); // broken pipe
        l.clear();
        assert_eq!(rd.read_line(&mut l).unwrap(), 0); // reader sees EOF
    }

    #[test]
    fn pump_returns_ok_when_outgoing_closes_after_drain() {
        let mut mem = Mem { inbox: Default::default(), written: Default::default(), closed: Default::default() };
        let written = mem.written.clone();
        let (otx, orx) = channel::<Vec<u8>>();
        let (itx, _irx) = channel::<Vec<u8>>();
        otx.send(b"bye\n".to_vec()).unwrap();
        drop(otx);
        assert!(pump(&mut mem, &orx, &itx, &AtomicBool::new(false)).is_ok());
        assert_eq!(&*written.lock().unwrap(), b"bye\n");
    }

    #[test]
    fn client_ops_roundtrip() {
        let a = attach_line(&v(&["--usb", "--fps", "120"]));
        assert_eq!(
            parse_client_op(&a).unwrap(),
            ClientOp::Attach(v(&["--usb", "--fps", "120", "--json-status"]))
        );
        let s = stop_sharing_line();
        assert_eq!(parse_client_op(&s).unwrap(), ClientOp::StopSharing);
        assert!(parse_client_op("{\"op\":\"bogus\"}").is_err());
    }

    #[test]
    fn boot_config_roundtrip_and_cache_snapshot() {
        let p = std::env::temp_dir().join(format!("rv-svc-cfg-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let def = ServiceBootConfig::load_from(&p);
        assert!(def.enabled);
        assert!(def.args.contains(&"--both".to_string()));
        assert!(validate_worker_args(&def.args).is_ok());
        let custom = ServiceBootConfig {
            enabled: false,
            args: v(&["--usb", "--fps", "90", "--display", "virtual", "--json-status"]),
        };
        custom.save_to(&p).unwrap();
        let loaded = ServiceBootConfig::load_from(&p);
        assert_eq!(loaded.enabled, custom.enabled);
        assert_eq!(loaded.args, v(&["--both", "--fps", "90", "--display", "virtual", "--json-status"]));
        let _ = std::fs::remove_file(&p);

        let mut cache = EventCache::default();
        cache.record(b"{\"event\":\"log\",\"level\":\"info\",\"msg\":\"boot\"}\n");
        cache.record(b"{\"event\":\"status\",\"state\":\"streaming\"}\n");
        cache.record(b"{\"event\":\"stats\",\"fps\":120}\n");
        let snap = cache.snapshot();
        assert_eq!(snap.len(), 3);
        assert!(String::from_utf8_lossy(&snap[0]).contains("boot"));
        assert!(String::from_utf8_lossy(&snap[1]).contains("streaming"));
        assert!(String::from_utf8_lossy(&snap[2]).contains("120"));
    }
}
