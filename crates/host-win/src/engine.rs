//! Host engine: Windows host for the USB second display (`rv-host`, and
//! `RemoteView.exe --host-worker`).
//!
//! Threads: video (capture+encode), audio (loopback+Opus), devices (USB/adb
//! polling), stdin (GUI commands, `--json-status` only), main (session, link
//! I/O, input). Frames cross threads as already-encoded bytes.
//!
//! The control contract for a GUI front-end is in `CONTROL_PROTOCOL.md`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rv_crypto::Keypair;
use crate::audio::{LoopbackCapture, OpusFrameEncoder, CHANNELS_RATE, FRAME_MS};
use crate::capture::{list_outputs, pick_output, CapturedFrame, Capturer, DesktopDuplicator};
use crate::control::{self, Command, DeviceItem, Level, State, Stats};
use crate::cursor::{CursorTracker, CursorUpdate};
use crate::logfile::{LogAssembler, WarnGate};
use crate::encode::{
    cap_software, clear_transient_blocks, create_encoder, hw_exhausted, on_hw_failure, CodecPref,
    EncodedUnit, EncoderConfig, EncoderKind, EncoderPref, HwFailAction, HwSupervisor, VideoEncoder,
    ENCODER_BLOCK_TTL,
};
use crate::input::{InputInjector, WinInjector};
use crate::vdisplay::{DisplayMode, ExistingOutput, VirtualDisplay};
use rv_proto::ControlMessage;
use rv_session::udp::{SharedPeer, UdpIo};
use rv_session::{slider_to_bitrate, DatagramIo, HostSession, HostSessionEvent};
use rv_usb_link::{adb, aoa, UsbDatagramLink};

const USAGE: &str = "rv-host [--both | --usb | --adb | --lan] [--otp N] [--width W --height H] [--fps F]
        [--idle-fps N (min FPS floor, 0 = off, default 10)]
        [--quality 1-100] [--codec auto|hevc|h264] [--encoder auto|hw|sw]
        [--display mirror|extend] [--json-status]
        [--mode WxH@Hz] [--output N] [--monitor NAME] [--bitrate-mbps N] [--bind ADDR:PORT]
        [--scan-all] [--list]
  --both  USB (AOA) AND Wi-Fi/LAN at the same time: one capture+encode pipeline fanned out to up to
          two clients (one per transport); same as `--usb --lan` together
  --usb   AOA bulk link, falls back to `adb reverse` (default when a device is attached)
  --adb   only the adb-reverse TCP fallback
  --lan   UDP on --bind (default 0.0.0.0:47800)
  --monitor NAME  display to share, e.g. \\\\.\\DISPLAY1 (default: the laptop's own panel)
  --json-status  machine-readable JSON lines on stdout / commands on stdin
                 (see CONTROL_PROTOCOL.md)";

macro_rules! info {
    ($($a:tt)*) => { control::log(Level::Info, &format!($($a)*)) };
}
/// Debug lines go to the log file only (no stdout `log` event, no GUI spam).
macro_rules! debug {
    ($($a:tt)*) => { crate::logfile::write_line("debug", &format!($($a)*)) };
}
macro_rules! warn {
    ($($a:tt)*) => { control::log(Level::Warn, &format!($($a)*)) };
}
macro_rules! error {
    ($($a:tt)*) => { control::log(Level::Error, &format!($($a)*)) };
}

/// Default minimum floor frame rate (`--idle-fps`).
const DEFAULT_IDLE_FPS: u32 = 10;

/// Milliseconds since the first call (monotonic, shared by the input and video threads).
fn mono_ms() -> u64 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Auto,
    Usb,
    Adb,
    Lan,
    /// USB and LAN served simultaneously (see `multi.rs`).
    Both,
}

mod lanpace;
mod multi;

struct Args {
    mode: Mode,
    mirror: bool,
    /// `--display virtual`: own SudoVDA monitor, made the primary display.
    virtual_primary: bool,
    display_mode: DisplayMode,
    output: Option<usize>,
    /// GDI device name of the output to share in mirror mode (None = auto: internal panel).
    monitor: Option<String>,
    fps: u32,
    /// Adaptive frame rate cap while the screen is static and there is no input (0 = off).
    idle_fps: u32,
    width: u32,
    height: u32,
    quality: u8,
    codec: CodecPref,
    encoder: EncoderPref,
    json: bool,
    bitrate_mbps: Option<u32>,
    bind: SocketAddr,
    otp: Option<String>,
    scan_all: bool,
    list: bool,
    audio_device: Option<String>,
    audio_volume: u32,
    audio_muted: bool,
    /// `--game-priority on|off` (default on): lower the GPU scheduling priority of the capture /
    /// convert device so a game on the same GPU wins.
    game_priority: bool,
    /// Unknown flags (and the value that followed) skipped instead of failing, so a newer GUI/service
    /// never kills an older worker (and vice versa). Logged once logging is up.
    ignored: Vec<String>,
}

/// Whether the engine's own parser accepts `argv` (used by the service to vet client requests).
pub fn check_args(argv: &[String]) -> Result<(), String> {
    parse_args(argv.to_vec()).map(|_| ())
}

fn parse_args(argv: Vec<String>) -> Result<Args, String> {
    let mut a = Args {
        mode: Mode::Auto,
        mirror: false,
        virtual_primary: false,
        display_mode: DisplayMode::TAB_S10_PLUS,
        output: None,
        monitor: None,
        fps: 60,
        idle_fps: DEFAULT_IDLE_FPS,
        width: 0,
        height: 0,
        quality: rv_session::DEFAULT_QUALITY,
        codec: CodecPref::Auto,
        encoder: EncoderPref::Auto,
        json: false,
        bitrate_mbps: None,
        bind: SocketAddr::from(([0, 0, 0, 0], 47800)),
        otp: None,
        scan_all: false,
        list: false,
        audio_device: None,
        audio_volume: 100,
        audio_muted: false,
        game_priority: true,
        ignored: Vec::new(),
    };
    let mut explicit_mode = false;
    let (mut saw_usb, mut saw_lan) = (false, false);
    let mut it = argv.into_iter().peekable();
    while let Some(k) = it.next() {
        let mut val = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match k.as_str() {
            "--usb" => {
                a.mode = Mode::Usb;
                saw_usb = true;
            }
            "--adb" => a.mode = Mode::Adb,
            "--lan" => {
                a.mode = Mode::Lan;
                saw_lan = true;
            }
            "--both" => a.mode = Mode::Both,
            "--display" => match val("--display")?.as_str() {
                "extend" => (a.mirror, a.virtual_primary) = (false, false),
                "mirror" => (a.mirror, a.virtual_primary) = (true, false),
                "virtual" => (a.mirror, a.virtual_primary) = (false, true),
                o => return Err(format!("--display: extend|mirror|virtual, got {o}")),
            },
            "--mode" => {
                a.display_mode = DisplayMode::parse(&val("--mode")?).ok_or("bad --mode, want WxH@Hz")?;
                explicit_mode = true;
            }
            "--output" => a.output = Some(val("--output")?.parse().map_err(|_| "bad --output")?),
            "--monitor" => a.monitor = Some(val("--monitor")?).filter(|m| !m.trim().is_empty()),
            "--fps" => {
                a.fps = val("--fps")?.parse().map_err(|_| "bad --fps")?;
                if !(1..=240).contains(&a.fps) {
                    return Err("--fps must be 1..=240".into());
                }
            }
            "--idle-fps" => {
                a.idle_fps = val("--idle-fps")?.parse().map_err(|_| "bad --idle-fps")?;
                if a.idle_fps > 240 {
                    return Err("--idle-fps must be 0..=240".into());
                }
            }
            "--audio-device" => a.audio_device = Some(val("--audio-device")?).filter(|s| !s.trim().is_empty()),
            "--audio-volume" => {
                a.audio_volume = val("--audio-volume")?.parse().map_err(|_| "bad --audio-volume")?;
                if a.audio_volume > 200 {
                    return Err("--audio-volume must be 0..=200".into());
                }
            }
            "--audio-mute" => a.audio_muted = true,
            "--game-priority" => {
                a.game_priority = match val("--game-priority")?.as_str() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    o => return Err(format!("--game-priority: on|off, got {o}")),
                }
            }
            "--width" => a.width = val("--width")?.parse().map_err(|_| "bad --width")?,
            "--height" => a.height = val("--height")?.parse().map_err(|_| "bad --height")?,
            "--quality" => {
                a.quality = val("--quality")?.parse().map_err(|_| "bad --quality")?;
                if !(1..=100).contains(&a.quality) {
                    return Err("--quality must be 1..=100".into());
                }
            }
            "--codec" => {
                a.codec = match val("--codec")?.as_str() {
                    "auto" => CodecPref::Auto,
                    "hevc" | "h265" => CodecPref::Hevc,
                    "h264" => CodecPref::H264,
                    o => return Err(format!("--codec: auto|hevc|h264, got {o}")),
                }
            }
            "--encoder" => {
                a.encoder = match val("--encoder")?.as_str() {
                    "auto" => EncoderPref::Auto,
                    "hw" => EncoderPref::Hw,
                    "sw" => EncoderPref::Sw,
                    o => return Err(format!("--encoder: auto|hw|sw, got {o}")),
                }
            }
            "--json-status" => a.json = true,
            "--bitrate-mbps" => a.bitrate_mbps = Some(val("--bitrate-mbps")?.parse().map_err(|_| "bad bitrate")?),
            "--bind" => a.bind = val("--bind")?.parse().map_err(|_| "bad --bind")?,
            "--otp" => {
                let o = val("--otp")?;
                if o.len() < 6 || o.len() > 9 || !o.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("--otp must be 6-9 digits".into());
                }
                a.otp = Some(o);
            }
            "--scan-all" => a.scan_all = true,
            "--list" => a.list = true,
            "-h" | "--help" => return Err(String::new()),
            o => {
                // Forward compatibility: skip the unknown flag and, if the next token is not itself
                // a flag, its value.
                let mut skipped = o.to_string();
                if o.starts_with('-') && it.peek().is_some_and(|n| !n.starts_with('-')) {
                    skipped.push(' ');
                    skipped.push_str(&it.next().unwrap_or_default());
                }
                a.ignored.push(skipped);
            }
        }
    }
    // `--usb --lan` (in any order) = both transports at once.
    if saw_usb && saw_lan {
        a.mode = Mode::Both;
    }
    if (a.width == 0) != (a.height == 0) {
        return Err("--width and --height must be given together".into());
    }
    if a.width > 0 && !explicit_mode {
        a.display_mode.width = a.width;
        a.display_mode.height = a.height;
    } else if a.width == 0 && !explicit_mode {
        // "Theo thiết bị nhận": size the virtual display like the last connected client.
        if let Some((w, h)) = read_client_mode() {
            a.display_mode.width = w;
            a.display_mode.height = h;
        }
    }
    Ok(a)
}

// --------------------------------------------------------------------------
// transports
// --------------------------------------------------------------------------

/// Cloneable handle on the LAN socket so it survives session restarts.
#[derive(Clone)]
struct LanHandle {
    _io: Arc<Mutex<UdpIo>>,
    rx: Arc<Mutex<Receiver<Vec<u8>>>>,
    peer: SharedPeer,
    established: Arc<AtomicBool>,
    /// Paced sender thread: every outgoing LAN datagram goes through it (see `lanpace`).
    pace: lanpace::PacedSender,
}

/// Truncates `s` to at most `max_bytes` UTF-8 bytes without splitting a char.
fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Datagram / byte counters of one link (black-screen debugging).
#[derive(Default)]
struct IoStats {
    dg_in: AtomicU64,
    dg_out: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
}

/// Snapshot of one link's cumulative counters for the benchmark (`bench::link_tick`).
#[allow(clippy::too_many_arguments)]
fn bench_link_tick(
    link: &'static str,
    io: &IoStats,
    usb: Option<&Arc<rv_usb_link::LinkStats>>,
    rtt_us: Option<u32>,
    decode_us: Option<u32>,
    loss_permille: u16,
    fec_floor: f32,
    rate_pct: u32,
) -> crate::bench::LinkTick {
    crate::bench::LinkTick {
        at: Instant::now(),
        link,
        rtt_us,
        loss_permille,
        decode_us,
        fec_floor,
        rate_pct,
        dg_out: io.dg_out.load(Ordering::Relaxed),
        bytes_out: io.bytes_out.load(Ordering::Relaxed),
        dg_in: io.dg_in.load(Ordering::Relaxed),
        usb: usb.map(|u| {
            let loc = u.location();
            crate::bench::UsbTick {
                speed: loc.speed,
                max_packet_out: loc.max_packet_out,
                raw_out_bytes: u.raw_out_bytes.load(Ordering::Relaxed),
                raw_in_bytes: u.raw_in_bytes.load(Ordering::Relaxed),
                write_errors: u.write_errors.load(Ordering::Relaxed),
                write_lat: u.write_lat_snapshot().to_vec(),
                write_us_total: u.write_us_total.load(Ordering::Relaxed),
                write_us_max: u.write_us_max.load(Ordering::Relaxed),
            }
        }),
    }
}

/// Sends the queued benchmark commands to every established client (`send` is called per client).
fn bench_drain_outbox(mut send: impl FnMut(ControlMessage) -> bool) {
    for (action, phase, secs) in crate::bench::take_outbox() {
        if send(ControlMessage::BenchCommand { action, phase, secs }) {
            crate::bench::delivered(1);
        }
    }
}

enum TransportKind {
    Stream(UsbDatagramLink),
    Lan(LanHandle),
}

/// Link abstraction so one session loop serves USB, adb and LAN.
struct Transport {
    kind: TransportKind,
    io: Arc<IoStats>,
}

impl DatagramIo for Transport {
    fn send(&mut self, buf: &[u8]) {
        self.io.dg_out.fetch_add(1, Ordering::Relaxed);
        self.io.bytes_out.fetch_add(buf.len() as u64, Ordering::Relaxed);
        match &mut self.kind {
            TransportKind::Stream(l) => l.send(buf),
            TransportKind::Lan(h) => h.pace.send(buf),
        }
    }
}

/// Keeps Windows system timer resolution at 1 ms for the host engine's lifetime
/// (without this, `sleep` / `recv_timeout` / `AcquireNextFrame` quantize to 15.625 ms,
/// capping streaming at ~58-64 FPS).
struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

impl HighResTimerGuard {
    fn new() -> Self {
        #[cfg(windows)]
        {
            // Win11: a request for a finer timer is ignored for background / windowless processes
            // unless the process opts out of timer-resolution throttling.
            crate::winperf::allow_fine_timer_resolution();
            let r = unsafe { windows::Win32::Media::timeBeginPeriod(1) };
            if r == 0 {
                info!("timer: Windows timeBeginPeriod(1) enabled");
                Self { active: true }
            } else {
                warn!("timer: timeBeginPeriod(1) returned {r}");
                Self { active: false }
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            unsafe {
                let _ = windows::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

fn boost_thread_priority(name: &str) {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
        if let Err(e) = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) {
            warn!("priority: SetThreadPriority({name}) failed: {e}");
        }
    }
    // Latency-critical thread (video / session): never EcoQoS-throttled.
    crate::winperf::full_speed_this_thread(name);
    #[cfg(not(windows))]
    let _ = name;
}

impl Transport {
    fn stream(l: UsbDatagramLink) -> Self {
        Self { kind: TransportKind::Stream(l), io: Arc::default() }
    }
    fn lan(h: LanHandle) -> Self {
        h.established.store(false, Ordering::Relaxed);
        *h.peer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Self { kind: TransportKind::Lan(h), io: Arc::default() }
    }
    fn try_recv(&mut self) -> Result<Option<Vec<u8>>, String> {
        let r = match &mut self.kind {
            TransportKind::Stream(l) => {
                if l.is_broken() {
                    return Err(format!("link write failed ({})", l.stats().last_error().unwrap_or_default()));
                }
                l.try_recv().map_err(|e| format!("{e} ({})", l.stats().last_error().unwrap_or_default()))
            }
            TransportKind::Lan(h) => match h.rx.lock().unwrap_or_else(|e| e.into_inner()).try_recv() {
                Ok(v) => Ok(Some(v)),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => Err("udp receiver stopped".into()),
            },
        };
        if let Ok(Some(v)) = &r {
            self.io.dg_in.fetch_add(1, Ordering::Relaxed);
            self.io.bytes_in.fetch_add(v.len() as u64, Ordering::Relaxed);
        }
        r
    }
    fn recv(&mut self, t: Duration) -> Result<Option<Vec<u8>>, String> {
        let r = match &mut self.kind {
            TransportKind::Stream(l) => {
                if l.is_broken() {
                    return Err(format!("link write failed ({})", l.stats().last_error().unwrap_or_default()));
                }
                l.recv_timeout(t).map_err(|e| format!("{e} ({})", l.stats().last_error().unwrap_or_default()))
            }
            TransportKind::Lan(h) => match h.rx.lock().unwrap_or_else(|e| e.into_inner()).recv_timeout(t) {
                Ok(v) => Ok(Some(v)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(_) => Err("udp receiver stopped".into()),
            },
        };
        if let Ok(Some(v)) = &r {
            self.io.dg_in.fetch_add(1, Ordering::Relaxed);
            self.io.bytes_in.fetch_add(v.len() as u64, Ordering::Relaxed);
        }
        r
    }
    fn reliable(&self) -> bool {
        matches!(self.kind, TransportKind::Stream(_))
    }
    fn usb_stats(&self) -> Option<Arc<rv_usb_link::LinkStats>> {
        match &self.kind {
            TransportKind::Stream(l) => Some(l.stats()),
            TransportKind::Lan(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LanPeerDecision {
    Accept,
    AcceptNewPeer,
    DropWrongPeer,
    DropUnestablishedNonMsg1,
}

/// True when `buf` is a Noise handshake `msg1` packet (`[0xA5, 1, session_id(4B), ...]`).
fn is_handshake_msg1(buf: &[u8]) -> bool {
    buf.len() >= 6 && buf[0] == 0xA5 && buf[1] == 1
}

/// Decides whether an incoming LAN UDP datagram from `from` should be accepted and whether
/// `active_peer` should be updated:
/// - When `established == true`: strictly accept only the active peer.
/// - When `established == false`: a valid `msg1` may replace a stale/dead peer (new ephemeral
///   client port on retry), while non-`msg1` packets never lock an empty peer slot.
fn decide_lan_peer(
    active_peer: &mut Option<SocketAddr>,
    established: bool,
    from: SocketAddr,
    buf: &[u8],
) -> LanPeerDecision {
    if established {
        return match *active_peer {
            Some(cur) if cur == from => LanPeerDecision::Accept,
            _ => LanPeerDecision::DropWrongPeer,
        };
    }
    if is_handshake_msg1(buf) {
        let changed = *active_peer != Some(from);
        *active_peer = Some(from);
        return if changed {
            LanPeerDecision::AcceptNewPeer
        } else {
            LanPeerDecision::Accept
        };
    }
    match *active_peer {
        Some(cur) if cur == from => LanPeerDecision::Accept,
        Some(_) => LanPeerDecision::DropWrongPeer,
        None => LanPeerDecision::DropUnestablishedNonMsg1,
    }
}

/// True for the "peer socket is gone" errors a UDP socket reports for ICMP unreachable replies.
fn is_conn_reset(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::ConnectionReset
        || e.kind() == std::io::ErrorKind::ConnectionRefused
        || matches!(e.raw_os_error(), Some(10054) | Some(10061) | Some(10051) | Some(10065))
}

/// `WSAIoctl(SIO_UDP_CONNRESET, FALSE)`: stop Windows from turning ICMP port-unreachable replies into
/// `WSAECONNRESET` errors on later `recv_from` calls.
#[cfg(windows)]
fn disable_udp_connreset(sock: &tokio::net::UdpSocket) -> Result<(), String> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{WSAIoctl, SIO_UDP_CONNRESET, SOCKET};
    let s = SOCKET(sock.as_raw_socket() as usize);
    let off: u32 = 0; // BOOL FALSE
    let mut returned: u32 = 0;
    let r = unsafe {
        WSAIoctl(
            s,
            SIO_UDP_CONNRESET,
            Some(&off as *const u32 as *const core::ffi::c_void),
            std::mem::size_of::<u32>() as u32,
            None,
            0,
            &mut returned,
            None,
            None,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(format!("WSAIoctl(SIO_UDP_CONNRESET) failed: {}", std::io::Error::last_os_error()))
    }
}

fn open_lan(bind: SocketAddr, host_id: [u8; 16], sh: Arc<Shared>) -> Result<LanHandle, String> {
    let (tx, rx) = mpsc::sync_channel(512);
    let (ready_tx, ready_rx) = mpsc::channel();
    let established = Arc::new(AtomicBool::new(false));
    let est_reader = established.clone();
    let sh_thread = sh.clone();
    std::thread::spawn(move || {
        let sh = sh_thread;
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = ready_tx.send(Err(format!("tokio runtime: {e}")));
                return;
            }
        };
        rt.block_on(async move {
            match UdpIo::bind(bind, None) {
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                }
                Ok((io, sock)) => {
                    // Windows: an ICMP "port unreachable" (peer socket closed / app killed) makes the NEXT
                    // recv_from fail with WSAECONNRESET and used to kill this receiver. Turn that off.
                    #[cfg(windows)]
                    {
                        match disable_udp_connreset(&sock) {
                            Ok(()) => info!("LAN: SIO_UDP_CONNRESET disabled (ICMP port-unreachable no longer breaks the receiver)"),
                            Err(e) => warn!("LAN: {e}"),
                        }
                    }
                    let tuned = rv_transport::sockopt::tune_udp(&sock, 2 * 1024 * 1024);
                    info!("LAN: socket buffers send={} recv={} bytes, DSCP EF set={}", tuned.send_buf, tuned.recv_buf, tuned.tos_ok);
                    crate::bench::note(
                        "lan.dscp",
                        format!("EF tos=0x{:02X} IP_TOS set={} (Windows ignores IP_TOS without a QoS policy)", rv_transport::sockopt::DSCP_EF_TOS, tuned.tos_ok),
                    );
                    crate::bench::note("lan.socket_buffers", format!("send={} recv={}", tuned.send_buf, tuned.recv_buf));
                    crate::bench::register_lan_counters(io.counters());
                    let local_port = sock.local_addr().map(|a| a.port()).unwrap_or(bind.port());
                    let peer = io.peer_handle();
                    let _ = ready_tx.send(Ok(io));

                    // Broadcast LAN discovery beacons while LAN mode is active.
                    let sha = crate::sysinfo::GIT_SHA;
                    let announce = rv_transport::discovery::Announce {
                        host_id,
                        name: truncate_utf8(&control::computer_name(), rv_transport::discovery::MAX_NAME_LEN),
                        port: local_port,
                        flags: if sh.lan_open.load(Ordering::Relaxed) { rv_transport::discovery::FLAG_OPEN_PAIRING } else { 0 },
                        build: u32::from_str_radix(&sha[..sha.len().min(8)], 16).unwrap_or(0),
                        ips: Vec::new(), // filled per adapter by the beacon
                    };
                    let beacon_sh = sh.clone();
                    let beacon_task = tokio::spawn(async move {
                        let beacon = rv_transport::discovery::run_beacon(
                            announce,
                            Duration::from_secs(1),
                            rv_transport::discovery::DISCOVERY_PORT,
                        );
                        tokio::pin!(beacon);
                        let mut check = tokio::time::interval(Duration::from_millis(250));
                        loop {
                            tokio::select! {
                                res = &mut beacon => {
                                    if let Err(e) = res {
                                        warn!("LAN discovery beacon stopped: {e}");
                                    }
                                    break;
                                }
                                _ = check.tick() => {
                                    if beacon_sh.stop.load(Ordering::Relaxed) {
                                        break;
                                    }
                                }
                            }
                        }
                    });

                    let mut buf = vec![0u8; 65536]; // control packets (cursor, Android logs) can exceed one MTU
                    let mut logged_first_rx = false;
                    let mut last_rx_log: Option<Instant> = None;
                    let mut last_drop_log: Option<Instant> = None;
                    let mut last_err_log: Option<Instant> = None;
                    let mut recv_errs = 0u64;
                    loop {
                        let (n, from) = tokio::select! {
                            r = sock.recv_from(&mut buf) => match r {
                                Ok(v) => v,
                                Err(e) => {
                                    // NEVER leave the receive loop on a socket error: ICMP port unreachable
                                    // (WSAECONNRESET 10054), buffer/NET-DOWN blips, ... are per-datagram events.
                                    recv_errs += 1;
                                    if last_err_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                                        last_err_log = Some(Instant::now());
                                        warn!("LAN: recv_from error ignored ({e}, kind={:?}, total={recv_errs})", e.kind());
                                    }
                                    if sh.stop.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    if !is_conn_reset(&e) {
                                        tokio::time::sleep(Duration::from_millis(20)).await; // no hot loop on a persistent error
                                    }
                                    continue;
                                }
                            },
                            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                                if sh.stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                continue;
                            }
                        };
                        // Ignore LAN discovery beacons (including our own broadcast on port 47800).
                        if n >= rv_transport::discovery::MAGIC.len()
                            && buf[..rv_transport::discovery::MAGIC.len()] == rv_transport::discovery::MAGIC
                        {
                            continue;
                        }
                        let is_est = est_reader.load(Ordering::Relaxed);
                        let (decision, cur_peer) = {
                            let mut guard = peer.lock().unwrap_or_else(|e| e.into_inner());
                            let d = decide_lan_peer(&mut guard, is_est, from, &buf[..n]);
                            (d, *guard)
                        };
                        match decision {
                            LanPeerDecision::AcceptNewPeer => {
                                if !logged_first_rx || last_rx_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                                    logged_first_rx = true;
                                    last_rx_log = Some(Instant::now());
                                    info!("LAN: rx handshake msg1 from {from} ({n}B, active_peer updated)");
                                }
                            }
                            LanPeerDecision::Accept => {
                                if !logged_first_rx {
                                    logged_first_rx = true;
                                    last_rx_log = Some(Instant::now());
                                    info!("LAN: rx first packet from {from} ({n}B)");
                                }
                            }
                            LanPeerDecision::DropWrongPeer | LanPeerDecision::DropUnestablishedNonMsg1 => {
                                if last_drop_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                                    last_drop_log = Some(Instant::now());
                                    warn!(
                                        "LAN: dropped packet from {from} ({n}B, established={is_est}, active_peer={cur_peer:?}, reason={decision:?})"
                                    );
                                }
                                continue;
                            }
                        }
                        if let Err(mpsc::TrySendError::Disconnected(_)) = tx.try_send(buf[..n].to_vec()) {
                            break;
                        }
                    }
                    beacon_task.abort();
                }
            }
        });
    });
    let io: UdpIo = ready_rx.recv().map_err(|e| e.to_string())??;
    info!(
        "LAN: listening on {bind} (discovery beacon on UDP {}), pairing mode: {}, host build {}",
        rv_transport::discovery::DISCOVERY_PORT,
        if sh.lan_open.load(Ordering::Relaxed) { "open (PIN-less, code 000000)" } else { "pin" },
        crate::sysinfo::GIT_SHA
    );
    let peer = io.peer_handle();
    let io = Arc::new(Mutex::new(io));
    let pace = lanpace::PacedSender::spawn(io.clone());
    Ok(LanHandle { _io: io, rx: Arc::new(Mutex::new(rx)), peer, established, pace })
}

fn open_usb(a: &Args, token: &str, sh: Option<&Shared>) -> Result<(Transport, &'static str), String> {
    open_usb_opts(a.mode == Mode::Adb, a.scan_all, token, sh)
}

fn open_usb_opts(adb_only: bool, scan_all: bool, token: &str, sh: Option<&Shared>) -> Result<(Transport, &'static str), String> {
    // Keep 127.0.0.1:ADB_PORT persistently bound before any AOA probing so `adbd`
    // reverse-forwarded connections never hit Windows' 2 s loopback WSAECONNREFUSED (`đầu kia đã đóng`).
    let _ = adb::ensure_listener();
    if let Ok(Some(l)) = adb::accept_pending() {
        info!("USB: accepted queued adb reverse connection on tcp:{}", rv_usb_link::ADB_PORT);
        return Ok((Transport::stream(l), "adb"));
    }
    let aoa_driver_broken = sh.is_some_and(|s| s.usb_aoa_driver_broken.load(Ordering::Relaxed));
    if !adb_only && !aoa_driver_broken {
        let info = aoa::AccessoryInfo::new(&control::computer_name(), token);
        match aoa::AoaDevice::connect(&info, scan_all, Duration::from_secs(8)) {
            Ok(dev) => {
                if let Some(sh) = sh {
                    sh.usb_aoa_access_fails.store(0, Ordering::Relaxed);
                }
                let loc = dev.location();
                info!("USB: AOA accessory open bus={} addr={} iface={} ep_in=0x{:02x} ep_out=0x{:02x}", loc.bus, loc.address, loc.iface, loc.ep_in, loc.ep_out);
                info!(
                    "USB: link speed={} bulk_out_wMaxPacketSize={}{}",
                    loc.speed,
                    loc.max_packet_out,
                    if loc.speed == "high" || loc.speed == "full" || loc.speed == "low" {
                        " (WARN: not SuperSpeed - check the cable/port; USB 2.0 caps throughput ~280-330 Mbps)"
                    } else {
                        ""
                    }
                );
                crate::bench::note("usb.link_speed", loc.speed);
                crate::bench::note("usb.bulk_out_wMaxPacketSize", loc.max_packet_out.to_string());
                info!("USB: AOA accessory open (identity {}/{} v{}, description \"{}\")", info.manufacturer, info.model, info.version, info.description);
                return Ok((Transport::stream(UsbDatagramLink::from_aoa(dev)), "usb"));
            }
            Err(e) => {
                warn!("USB: AOA failed: {e}");
                if let Some(sh) = sh {
                    if e.is_driver_or_access_error() && !sh.usb_link_open.load(Ordering::Relaxed) {
                        let fails = sh.usb_aoa_access_fails.fetch_add(1, Ordering::Relaxed) + 1;
                        if fails >= 2 && !sh.usb_aoa_driver_broken.swap(true, Ordering::Relaxed) {
                            warn!("USB: AOA bị từ chối/thiếu driver WinUSB cho interface 0 (thường gặp ở 18D1:2D01 khi bật Gỡ lỗi USB); báo GUI cài WinUSB cho MI_00 và thử dự phòng ADB reverse");
                            sh.dev_refresh.store(true, Ordering::Relaxed);
                        }
                    } else {
                        sh.usb_aoa_access_fails.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    if adb::device_present() {
        info!("USB: trying adb reverse tcp:{}", rv_usb_link::ADB_PORT);
        // The persistent listener stays bound on timeout, so 3 s keeps stop/kick responsive
        // without ever dropping a queued Android client.
        let l = adb::connect(Duration::from_secs(3)).map_err(|e| e.to_string())?;
        return Ok((Transport::stream(l), "adb"));
    }
    Err("no USB link: AOA failed and no adb device".into())
}

// --------------------------------------------------------------------------
// shared state between threads
// --------------------------------------------------------------------------

struct Shared {
    ready: AtomicBool,
    idr: AtomicBool,
    paused: AtomicBool,
    /// Make the cursor thread forget its state: shape + position are re-sent (new session, IDR request).
    cursor_reset: AtomicBool,
    /// Pending `ControlMessage::RequestLog` to send to the connected Android client.
    log_request: AtomicBool,
    stop: AtomicBool,
    usb_present: AtomicBool,
    quality: AtomicU32,
    fps: AtomicU32,
    /// Minimum floor frame rate when the screen is static (0 = 1 FPS keepalive); applied live.
    idle_fps: AtomicU32,
    audio_volume: AtomicU32,
    audio_muted: AtomicBool,
    /// 0 = native capture size.
    width: AtomicU32,
    height: AtomicU32,
    /// 0 = derive from the quality slider.
    bitrate_override_bps: AtomicU32,
    /// Bumped whenever quality/fps/size/bitrate settings change.
    cfg_gen: AtomicU32,
    /// `codec_flags` of the live encoder (0 = none yet).
    codec_flag: AtomicU32,
    /// Client advertised HEVC decode in Hello (assumed until a Hello says otherwise).
    client_hevc: AtomicBool,
    /// Client panel / decoder hints from `Hello` (0 = unspecified).
    client_max_w: AtomicU32,
    client_max_h: AtomicU32,
    client_max_fps: AtomicU32,
    /// A USB/adb link is open right now (do not probe accessory devices).
    usb_link_open: AtomicBool,
    /// `true` when streaming over USB-only (Peak-Constrained VBR); `false` when Wi-Fi/LAN is active.
    reliable_link: AtomicBool,
    /// Friendly name from the client's `DeviceInfo`.
    peer_name: Mutex<Option<String>>,
    /// Ask the device poller to publish a fresh list now.
    dev_refresh: AtomicBool,
    /// The input desktop is the lock screen / a secure desktop (nothing can be captured or injected).
    locked: AtomicBool,
    /// Both mode: no USB client / pending transport exists, the opener thread may probe the device.
    usb_slot_free: AtomicBool,
    /// Both mode: an unestablished AOA link has received 0 bytes for >= 2 s; arm ADB reverse in
    /// the background and promote an incoming ADB client immediately to evict the silent AOA slot.
    usb_aoa_silent: AtomicBool,
    /// Both mode: probe USB right now (GUI "Kết nối").
    usb_kick: AtomicBool,
    /// Both mode: `mono_ms() + 1` when an open USB link broke (0 = none): probe fast for a while.
    usb_lost_ms: AtomicU64,
    /// Set when AOA on an attached accessory repeatedly fails with `Access`/`NotSupported` or immediate
    /// 0-byte `Input/Output Error` (typically `18D1:2D01` missing WinUSB on `MI_00`): causes `list_devices`
    /// to report `driver_ok=false` so the GUI auto-installs WinUSB for `MI_00`.
    usb_aoa_driver_broken: AtomicBool,
    /// Consecutive `Access`/`NotSupported` failures when opening AOA while `usb_link_open == false`.
    usb_aoa_access_fails: AtomicU32,
    /// Both mode: (name, address) of the connected Wi-Fi client, shown in the device list.
    lan_peer_name: Mutex<Option<(String, String)>>,
    /// LAN pairing is PIN-less ("open", fixed code 000000) for this worker; advertised in the beacon.
    lan_open: AtomicBool,
    /// Last LAN bind / receiver error (shown in the GUI status); `None` when the Wi-Fi socket is fine.
    lan_error: Mutex<Option<String>>,
    /// Encoder bitrate scale in percent (30..=100) driven by the LAN congestion controller; 100 = off.
    lan_rate_pct: AtomicU32,
    /// Desktop rectangle of the display being captured (follows mode changes).
    cap_rect: Mutex<crate::Rect>,
    /// Updated GDI output name if SudoVDA is renumbered after Winlogon -> Default or sleep/wake.
    preferred_output: Mutex<Option<String>>,
    /// Wakes suspended video/audio/cursor threads immediately when `ready`, `paused`, or `stop` changes.
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

impl Shared {
    fn bump(&self) {
        self.cfg_gen.fetch_add(1, Ordering::SeqCst);
    }

    fn notify_wake(&self) {
        let _g = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.wake_cv.notify_all();
    }

    fn wait_wake(&self, max_wait: Duration) {
        let g = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.wake_cv.wait_timeout(g, max_wait);
    }

    fn set_ready(&self, ready: bool) {
        let prev = self.ready.swap(ready, Ordering::SeqCst);
        if ready && !prev {
            self.notify_wake();
        }
    }

    fn set_paused(&self, paused: bool) -> bool {
        let prev = self.paused.swap(paused, Ordering::SeqCst);
        if prev && !paused {
            self.notify_wake();
        }
        prev
    }

    fn set_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.notify_wake();
    }
}

struct VideoOut {
    frame_id: u32,
    ts_us: u32,
    key: bool,
    codec_flag: u8,
    /// Monotonic config epoch bumped on encoder create / rebuild / actual encoded size change.
    config_epoch: u64,
    /// Actual encoded frame dimensions & rate matching this access unit.
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    data: Vec<u8>,
    /// When the video thread queued it (benchmark: wait in the channel before the session loop).
    enq: Instant,
}

struct AudioOut {
    seq: u16,
    ts_us: u32,
    payload: Vec<u8>,
}

#[derive(Clone, Copy)]
struct ActiveEnc {
    kind: EncoderKind,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    config_epoch: u64,
}

enum VideoEvent {
    Active(ActiveEnc),
    RateUpdate { fps: u32, bitrate_bps: u32 },
    Bitrate(u32),
    Stats { fps: f64, kbps: u64, encode_ms: f64 },
    Fatal(String),
}

/// Wire-level stream configuration sent via `DisplayConfigChange` + `StreamConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WireStreamConfig {
    pub config_epoch: u64,
    pub codec: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

impl WireStreamConfig {
    fn from_active(a: ActiveEnc) -> Self {
        Self {
            config_epoch: a.config_epoch,
            codec: a.kind.codec_flag(),
            width: a.width,
            height: a.height,
            fps: a.fps,
            bitrate_kbps: a.bitrate_bps / 1000,
        }
    }

    fn from_video_out(v: &VideoOut) -> Self {
        Self {
            config_epoch: v.config_epoch,
            codec: v.codec_flag,
            width: v.width,
            height: v.height,
            fps: v.fps,
            bitrate_kbps: v.bitrate_bps / 1000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigEmitAction {
    None,
    /// Structural change (first config, codec, WxH, or config_epoch): send `DisplayConfigChange`
    /// and `StreamConfig` immediately before the matching IDR frame.
    Full(WireStreamConfig),
    /// Rate-only live update (same codec, WxH, and epoch): send `StreamConfig` only, debounced.
    RateOnly(WireStreamConfig),
}

/// Per-client `VideoConfig` emission controller:
/// - Structural changes (`config_epoch`, `codec`, `width`, `height`) emit immediately with zero
///   debounce so a `1278x800` IDR is NEVER sent under a `2800x1752` `VideoConfig`.
/// - Rate-only changes (`fps` / `bitrate_kbps` via live `update_rate`) are debounced and minor
///   bitrate jitters (< 10% and < 1000 kbps) are suppressed so Android `MediaCodec` is never spammed.
pub(crate) struct StreamConfigEmitter {
    sent: Option<WireStreamConfig>,
    pending_rate: Option<(u32, u32, Instant)>,
    last_rate_sent: Option<Instant>,
}

impl StreamConfigEmitter {
    const RATE_SETTLE: Duration = Duration::from_millis(450);
    const RATE_MIN_GAP: Duration = Duration::from_millis(1500);
    const BITRATE_MINOR_PCT: u32 = 10;
    const BITRATE_MINOR_KBPS: u32 = 1000;

    pub(crate) fn new() -> Self {
        Self { sent: None, pending_rate: None, last_rate_sent: None }
    }

    pub(crate) fn reset(&mut self) {
        self.sent = None;
        self.pending_rate = None;
        self.last_rate_sent = None;
    }

    pub(crate) fn has_sent(&self) -> bool {
        self.sent.is_some()
    }

    pub(crate) fn needs_structural(&self, cfg: WireStreamConfig) -> bool {
        self.sent.is_none_or(|s| {
            s.config_epoch != cfg.config_epoch
                || s.codec != cfg.codec
                || s.width != cfg.width
                || s.height != cfg.height
        })
    }

    pub(crate) fn emit_structural(&mut self, cfg: WireStreamConfig, now: Instant) -> ConfigEmitAction {
        if self.needs_structural(cfg) {
            self.sent = Some(cfg);
            self.pending_rate = None;
            self.last_rate_sent = Some(now);
            ConfigEmitAction::Full(cfg)
        } else {
            ConfigEmitAction::None
        }
    }

    pub(crate) fn note_rate(&mut self, fps: u32, bitrate_kbps: u32, now: Instant) {
        if let Some(s) = self.sent {
            if s.fps == fps && s.bitrate_kbps == bitrate_kbps {
                self.pending_rate = None;
                return;
            }
        }
        match self.pending_rate {
            Some((prev_fps, _prev_kbps, since)) => {
                // Reset settling timer if FPS changed so rapid 60 <-> 120 blips collapse cleanly.
                let next_since = if prev_fps != fps { now } else { since };
                self.pending_rate = Some((fps, bitrate_kbps, next_since));
            }
            None => {
                self.pending_rate = Some((fps, bitrate_kbps, now));
            }
        }
    }

    pub(crate) fn poll_rate(&mut self, now: Instant) -> ConfigEmitAction {
        let (Some(mut s), Some((fps, kbps, since))) = (self.sent, self.pending_rate) else {
            return ConfigEmitAction::None;
        };
        if s.fps == fps && s.bitrate_kbps == kbps {
            self.pending_rate = None;
            return ConfigEmitAction::None;
        }
        let fps_changed = s.fps != fps;
        let kbps_diff = s.bitrate_kbps.abs_diff(kbps);
        let bitrate_significant =
            kbps_diff * 100 >= s.bitrate_kbps.max(1) * Self::BITRATE_MINOR_PCT
                || kbps_diff >= Self::BITRATE_MINOR_KBPS;
        if !fps_changed && !bitrate_significant {
            self.pending_rate = None;
            return ConfigEmitAction::None;
        }
        if now.saturating_duration_since(since) < Self::RATE_SETTLE {
            return ConfigEmitAction::None;
        }
        if self.last_rate_sent.is_some_and(|t| now.saturating_duration_since(t) < Self::RATE_MIN_GAP) {
            return ConfigEmitAction::None;
        }
        s.fps = fps;
        s.bitrate_kbps = kbps;
        self.sent = Some(s);
        self.pending_rate = None;
        self.last_rate_sent = Some(now);
        ConfigEmitAction::RateOnly(s)
    }
}

/// True when an encoder error message reflects a transient DXGI/D3D11 desktop-switch,
/// Winlogon/UAC transition, or device reset rather than a broken hardware codec.
fn is_transient_device_reset_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("access_lost")
        || lower.contains("access lost")
        || lower.contains("0x887a0026")
        || lower.contains("device_removed")
        || lower.contains("device removed")
        || lower.contains("0x887a0005")
        || lower.contains("device_reset")
        || lower.contains("device reset")
        || lower.contains("0x887a0007")
        || lower.contains("device_hung")
        || lower.contains("0x887a0006")
        || lower.contains("session_disconnected")
        || lower.contains("0x887a0028")
}

struct VideoPrefs {
    codec: CodecPref,
    encoder: EncoderPref,
    prefer_virtual: bool,
}

/// A hardware encoder was declared broken: retry it once without D3D, else
/// put it on bounded cooldown (`ENCODER_BLOCK_TTL`) and try the next encoder.
fn hw_gave_up(kind: EncoderKind, uses_d3d: bool, hevc_ok: bool, reason: &str) {
    warn!("video: hardware encoder {} failed ({reason})", kind.name());
    match on_hw_failure(kind, uses_d3d, hevc_ok) {
        HwFailAction::RetryWithoutD3d => {
            info!("video: {} will be retried in system-memory mode (no D3D11 manager) after the other encoder's D3D path", kind.name())
        }
        HwFailAction::NextEncoder => {
            info!("video: {} on transient cooldown; trying the next hardware encoder", kind.name())
        }
        HwFailAction::UseSoftware => {
            warn!("video: all hardware encoders on cooldown; temporarily falling back to OpenH264")
        }
    }
}

/// Encode size for a capture of `nw x nh` when the client / GUI asked for at
/// most `rw x rh` (0 = no limit): the capture's own aspect ratio is kept (the
/// client letterboxes), the picture is never stretched or enlarged.
/// Near-identical aspect ratios (< 1% difference, e.g. 2800x1752 -> 2560x1600)
/// snap to the exact requested dimensions so hardware decoders receive clean
/// 16-px aligned resolutions instead of odd sizes like 2556x1600.
static VDD_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by the `reset_display` command: the next client Hello rebuilds the virtual display even
/// when the remembered size already matches (so it always follows the device plugged in now).
static RESET_DISPLAY_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn client_mode_path() -> Option<std::path::PathBuf> {
    crate::control::shared_data_dir().map(|d| d.join("client_mode.txt"))
}

fn read_client_mode() -> Option<(u32, u32)> {
    let t = std::fs::read_to_string(client_mode_path()?).ok()?;
    let (w, h) = t.trim().split_once('x')?;
    let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
    ((640..=7680).contains(&w) && (480..=4320).contains(&h)).then_some((w & !1, h & !1))
}

/// Auto-resolution: remember the client's native size; if the virtual display was built for a
/// different size, restart the worker (the service respawns it) so SudoVDA matches the client.
fn adopt_client_mode(sh: &Shared, max_w: u32, max_h: u32) {
    if !VDD_ACTIVE.load(Ordering::Relaxed)
        || sh.width.load(Ordering::Relaxed) != 0
        || sh.height.load(Ordering::Relaxed) != 0
        || !(640..=7680).contains(&max_w)
        || !(480..=4320).contains(&max_h)
    {
        return;
    }
    let want = (max_w & !1, max_h & !1);
    let have = read_client_mode().unwrap_or((2800, 1752));
    let forced = RESET_DISPLAY_PENDING.swap(false, Ordering::SeqCst);
    if want == have && !forced {
        return;
    }
    if forced {
        info!("vdd: tạo lại màn hình ảo theo thiết bị {}x{} (reset khi mở ứng dụng)", want.0, want.1);
    }
    if let Some(p) = client_mode_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if std::fs::write(&p, format!("{}x{}", want.0, want.1)).is_ok() {
            info!("auto resolution: client {}x{} != virtual display {}x{}; restarting host", want.0, want.1, have.0, have.1);
            std::thread::sleep(Duration::from_millis(300));
            std::process::exit(0);
        }
    }
}

fn fit_size(nw: u32, nh: u32, rw: u32, rh: u32) -> (u32, u32) {
    if rw == 0 || rh == 0 || nw == 0 || nh == 0 || (rw >= nw && rh >= nh) {
        return (nw, nh);
    }
    if rw <= nw && rh <= nh {
        let ar_cap = f64::from(nw) / f64::from(nh);
        let ar_req = f64::from(rw) / f64::from(rh);
        if (ar_req / ar_cap - 1.0).abs() < 0.01 {
            return (rw, rh);
        }
    }
    let k = (f64::from(rw) / f64::from(nw)).min(f64::from(rh) / f64::from(nh));
    (((f64::from(nw) * k).round() as u32).max(2), ((f64::from(nh) * k).round() as u32).max(2))
}

fn is_gpu_frame(frame: &CapturedFrame) -> bool {
    #[cfg(windows)]
    {
        frame.texture().is_some()
    }
    #[cfg(not(windows))]
    {
        let _ = frame;
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoPacingDecision {
    encode_now: bool,
    min_interval: Duration,
}

/// Computes the DXGI `acquire()` timeout (ms) before knowing if the next frame arrived.
/// Never slows down active capture, and tightens wait slightly when approaching the floor tick.
fn acquire_wait_ms(fps: u32, floor_fps: u32, dirty: bool, elapsed_since_encode: Duration) -> u32 {
    if dirty {
        return 0;
    }
    let eff_fps = fps.max(1);
    let base_wait = (1000 / eff_fps).clamp(2, 8);
    let eff_floor = floor_fps.min(eff_fps);
    if eff_floor > 0 {
        let floor_iv = Duration::from_micros(1_000_000 / u64::from(eff_floor));
        let rem_ms = floor_iv.saturating_sub(elapsed_since_encode).as_millis() as u32;
        base_wait.min(rem_ms.max(1)).max(1)
    } else {
        base_wait
    }
}

/// Evaluates whether `video_thread` should encode right now:
/// - `dirty` frames always pace at the full target `fps` (never capped down to `floor_fps`).
/// - Static screens never drop below `floor_fps` when `floor_fps > 0` (repeating `last_frame`),
///   or fall back to 1 FPS keepalive when `floor_fps == 0`.
fn evaluate_video_pacing(
    fps: u32,
    floor_fps: u32,
    dirty: bool,
    elapsed_since_encode: Duration,
    elapsed_since_sent: Duration,
    want_idr: bool,
) -> VideoPacingDecision {
    let eff_fps = fps.max(1);
    let min_interval = Duration::from_micros(1_000_000 / u64::from(eff_fps));
    let tol = (min_interval / 4).min(Duration::from_millis(2));
    let due = dirty && elapsed_since_encode + tol >= min_interval;
    let eff_floor = floor_fps.min(eff_fps);
    let floor_due = if eff_floor > 0 {
        let floor_iv = Duration::from_micros(1_000_000 / u64::from(eff_floor));
        let floor_tol = (floor_iv / 4).min(Duration::from_millis(2));
        elapsed_since_encode + floor_tol >= floor_iv
    } else {
        elapsed_since_sent > Duration::from_secs(1)
    };
    VideoPacingDecision {
        encode_now: due || want_idr || floor_due,
        min_interval,
    }
}

/// Follows the delivered frame rate so the encoder's rate control allocates bits for the frames that
/// are really produced (a 60 fps game on a 120 fps stream otherwise only ever spends half its budget
/// per frame). Rising is applied at once (a burst of content must not be starved), falling needs two
/// consecutive 0.5 s windows at least 20% below the current value.
struct RcFpsAdapter {
    cur: u32,
    win_start: Instant,
    win_frames: u32,
    low_windows: u32,
    /// The encoder refused a live frame-rate change: stop trying until it is rebuilt.
    unsupported: bool,
}

impl RcFpsAdapter {
    const WINDOW: Duration = Duration::from_millis(500);
    const FAST_CHECK: Duration = Duration::from_millis(100);

    fn new(target: u32, now: Instant) -> Self {
        // Default OFF: live HevcFrameRate changes (every >=100 ms) can perturb AMF VBR/VBV mid-GOP.
        // Opt in with `RV_RC_FPS_ADAPT=1`.
        Self { cur: target.max(1), win_start: now, win_frames: 0, low_windows: 0, unsupported: !Self::env_enabled() }
    }

    fn env_enabled() -> bool {
        std::env::var("RV_RC_FPS_ADAPT")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
    }

    #[cfg(test)]
    fn new_enabled(target: u32, now: Instant) -> Self {
        Self { cur: target.max(1), win_start: now, win_frames: 0, low_windows: 0, unsupported: false }
    }

    /// One encoded frame was delivered at `now`. Returns the rate-control fps to apply, if it changes.
    fn on_frame(&mut self, now: Instant, target: u32) -> Option<u32> {
        if self.unsupported {
            return None;
        }
        self.win_frames += 1;
        let el = now.saturating_duration_since(self.win_start);
        if el < Self::FAST_CHECK {
            return None;
        }
        let measured = f64::from(self.win_frames) / el.as_secs_f64();
        let want = crate::encode::amf::rate_control_fps_for(measured, target);
        if want * 10 > self.cur * 11 && self.win_frames >= 4 {
            // Content sped up: follow immediately (and restart the window at the new rate).
            self.cur = want;
            self.low_windows = 0;
            self.win_start = now;
            self.win_frames = 0;
            return Some(want);
        }
        if el < Self::WINDOW {
            return None;
        }
        self.win_start = now;
        self.win_frames = 0;
        if want * 5 <= self.cur * 4 {
            self.low_windows += 1;
            if self.low_windows >= 2 {
                self.low_windows = 0;
                self.cur = want;
                return Some(want);
            }
        } else {
            self.low_windows = 0;
        }
        None
    }
}

fn video_thread(
    out_name: String,
    out_rect: crate::Rect,
    prefs: VideoPrefs,
    start: Instant,
    sh: Arc<Shared>,
    tx: SyncSender<VideoOut>,
    ev: Sender<VideoEvent>,
) {
    boost_thread_priority("video");
    const IDLE_RELEASE_DELAY: Duration = Duration::from_secs(3);
    const DESKTOP_SWITCH_GRACE: Duration = Duration::from_millis(2500);
    const SLEEP_WAKE_JUMP: Duration = Duration::from_secs(2);

    let mut cap = Capturer::new(Some(out_name), out_rect);
    cap.set_prefer_virtual(prefs.prefer_virtual);
    let mut timer_guard: Option<HighResTimerGuard> = None;
    let mut idle_since: Option<Instant> = None;
    let mut ready_since: Option<Instant> = None;
    let mut desktop_switch_at: Option<Instant> = None;
    let mut last_loop_tick: Option<Instant> = None;
    let mut sup = HwSupervisor::new();
    let mut first_input: Option<Instant> = None;
    let mut accepted_inputs: u64 = 0;
    let mut transient_reset_count: u32 = 0;
    let mut hw_retry_count: u32 = 0;
    let mut last_hw_retry: Option<Instant> = None;
    let mut hw_output_since: Option<Instant> = None;
    let mut enc: Option<Box<dyn VideoEncoder>> = None;
    let mut enc_from_gpu = false;
    let mut enc_device_id: Option<u64> = None;
    let mut configured_target: Option<(u32, u32)> = None;
    let mut config_epoch: u64 = 0;
    let mut active: Option<ActiveEnc> = None;
    let mut seen_gen = u32::MAX;
    let mut fail_streak: u32 = 0;
    let mut empty_since: Option<Instant> = None;
    let mut frame_id = 0u32;
    let mut last_sent = Instant::now();
    let mut last_encode = Instant::now() - Duration::from_secs(1);
    let mut last_frame: Option<CapturedFrame> = None;
    // When the newest captured frame arrived and has not been encoded yet (benchmark: loop scheduling delay).
    let mut frame_fresh_at: Option<Instant> = None;
    let mut dirty = false;
    let mut seen_floor_fps: Option<u32> = None;
    let mut rc_adapt = RcFpsAdapter::new(60, Instant::now());
    let mut bitstream_dump = crate::dump::BitstreamDumper::from_env_or_flag();
    // stats window
    let (mut w_start, mut w_frames, mut w_bytes, mut w_enc) = (Instant::now(), 0u32, 0u64, Duration::ZERO);
    // Finished access units waiting to be forwarded (pipelined encoders deliver them out of band).
    let mut stash: Vec<EncodedUnit> = Vec::new();
    let mut logged_pipe_depth = 0usize;
    // `frame_id` only advances when an output is forwarded, so it cannot tell whether a frame was submitted.
    let mut submitted_first = false;
    // An encoded frame was dropped or encoder/size changed: discard delta frames until a real IDR arrives.
    let mut await_key: Option<Instant> = None;
    // Fallback self-healing for encoders without intra refresh: force an IDR this often (None = off).
    let mut periodic_idr: Option<Duration> = None;
    let mut last_key_out = Instant::now();

    // The encoder returned no output and nothing is in flight (sync: skipped / still starting).
    macro_rules! on_encoder_empty {
        ($k:expr, $d3d:expr, $force:expr) => {{
            let (k, d3d, force): (EncoderKind, bool, bool) = ($k, $d3d, $force);
            if force {
                sh.idr.store(true, Ordering::Relaxed);
            }
            let in_switch_grace = sh.locked.load(Ordering::Relaxed)
                || desktop_switch_at.is_some_and(|t| t.elapsed() < DESKTOP_SWITCH_GRACE);
            if k != EncoderKind::OpenH264 {
                // Never condemn AMF/MF on a static desktop (0 accepted inputs) or during a transient
                // desktop switch / Winlogon transition.
                if !in_switch_grace && accepted_inputs > 0 {
                    if let Some(fi) = first_input {
                        let el = fi.elapsed();
                        let enough_evidence = (accepted_inputs >= 3 && el > crate::encode::HW_FIRST_OUTPUT)
                            || el > Duration::from_secs(3);
                        if enough_evidence {
                            if let Some(reason) = sup.on_empty(el) {
                                let hevc_ok = sh.client_hevc.load(Ordering::Relaxed) && prefs.codec != CodecPref::H264;
                                hw_gave_up(k, d3d, hevc_ok, reason);
                                sh.idr.store(true, Ordering::Relaxed);
                                empty_since = None;
                                first_input = None;
                                accepted_inputs = 0;
                                enc = None;
                                active = None;
                                configured_target = None;
                            }
                        }
                    }
                }
            } else if accepted_inputs > 0 {
                // A software encoder that accepts input but never produces output for 2 s is broken.
                let since = *empty_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(2) {
                    warn!("video: encoder {} produced no output for 2 s; rebuilding", k.name());
                    empty_since = None;
                    first_input = None;
                    accepted_inputs = 0;
                    enc = None;
                    active = None;
                    configured_target = None;
                }
            }
        }};
    }
    // The encoder reported an error (submit or poll).
    macro_rules! on_encoder_error {
        ($err:expr, $k:expr, $d3d:expr) => {{
            let (err, k, d3d) = ($err, $k, $d3d);
            let err_str = err.to_string();
            let in_switch_grace = sh.locked.load(Ordering::Relaxed)
                || desktop_switch_at.is_some_and(|t| t.elapsed() < DESKTOP_SWITCH_GRACE)
                || is_transient_device_reset_error(&err_str);
            if k != EncoderKind::OpenH264 && in_switch_grace && transient_reset_count < 3 {
                transient_reset_count += 1;
                warn!(
                    "video: transient desktop-switch/DXGI reset on {} ({err_str}); preserving HW codec without blocking ({transient_reset_count}/3)",
                    k.name()
                );
                clear_transient_blocks();
                cap.set_nv12_target(None);
                cap.reopen();
                last_frame = None;
                dirty = false;
                ready_since = Some(Instant::now());
                desktop_switch_at = Some(Instant::now());
                sup = HwSupervisor::new();
                fail_streak = 0;
            } else {
                warn!("video: encode error: {err_str}");
                fail_streak += 1;
                if k != EncoderKind::OpenH264 {
                    // Error before any output, or repeated errors: put this HW path on bounded cooldown.
                    let first = sup.on_error();
                    let reason = first.or(if fail_streak >= 3 { Some("3 consecutive errors") } else { None });
                    if let Some(reason) = reason {
                        let hevc_ok = sh.client_hevc.load(Ordering::Relaxed) && prefs.codec != CodecPref::H264;
                        hw_gave_up(k, d3d, hevc_ok, reason);
                        fail_streak = 0;
                    }
                }
            }
            sh.idr.store(true, Ordering::Relaxed);
            // Rebuild cleanly on the next frame.
            empty_since = None;
            first_input = None;
            accepted_inputs = 0;
            enc = None;
            active = None;
            configured_target = None;
            stash.clear();
            std::thread::sleep(Duration::from_millis(50));
        }};
    }

    while !sh.stop.load(Ordering::Relaxed) {
        if let Ok(mut g) = sh.preferred_output.lock() {
            if let Some(name) = g.take() {
                cap.set_preferred_name(name);
            }
        }
        let ready = sh.ready.load(Ordering::Relaxed);
        let paused = sh.paused.load(Ordering::Relaxed);
        if !ready || paused {
            ready_since = None;
            last_loop_tick = None;
            if !ready {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= IDLE_RELEASE_DELAY
                    && (enc.is_some() || last_frame.is_some() || timer_guard.is_some())
                {
                    drop(enc.take());
                    drop(timer_guard.take());
                    cap.set_nv12_target(None);
                    cap.reopen();
                    last_frame = None;
                    dirty = false;
                    stash.clear();
                    active = None;
                    configured_target = None;
                    enc_from_gpu = false;
                    enc_device_id = None;
                    submitted_first = false;
                    await_key = None;
                    first_input = None;
                    accepted_inputs = 0;
                    sup = HwSupervisor::new();
                    fail_streak = 0;
                    empty_since = None;
                    transient_reset_count = 0;
                    hw_retry_count = 0;
                    last_hw_retry = None;
                    hw_output_since = None;
                    clear_transient_blocks();
                    sh.codec_flag.store(0, Ordering::SeqCst);
                    debug!("video: suspended capture + encoder after idle (~0% CPU/GPU)");
                }
                let wait = if enc.is_none() && last_frame.is_none() {
                    Duration::from_secs(1)
                } else {
                    Duration::from_millis(250)
                };
                sh.wait_wake(wait);
            } else {
                idle_since = None;
                sh.wait_wake(Duration::from_millis(250));
            }
            continue;
        }
        idle_since = None;
        if timer_guard.is_none() {
            timer_guard = Some(HighResTimerGuard::new());
        }

        // Sleep/wake or system-freeze jump watchdog: recover cleanly without poisoning AMF HEVC.
        let now_tick = Instant::now();
        if let Some(prev) = last_loop_tick {
            let jump = now_tick.saturating_duration_since(prev);
            if jump >= SLEEP_WAKE_JUMP {
                info!(
                    "video: sleep/wake or stall jump detected ({:.1} s); resetting capture + encoder without penalizing HW codec",
                    jump.as_secs_f64()
                );
                clear_transient_blocks();
                drop(enc.take());
                active = None;
                configured_target = None;
                stash.clear();
                cap.set_nv12_target(None);
                cap.reopen();
                last_frame = None;
                dirty = false;
                submitted_first = false;
                await_key = Some(now_tick);
                ready_since = Some(now_tick);
                desktop_switch_at = Some(now_tick);
                sup = HwSupervisor::new();
                first_input = None;
                accepted_inputs = 0;
                fail_streak = 0;
                empty_since = None;
                transient_reset_count = 0;
                sh.idr.store(true, Ordering::Relaxed);
                last_loop_tick = Some(now_tick);
                continue;
            }
        }
        last_loop_tick = Some(now_tick);

        let rs = *ready_since.get_or_insert_with(Instant::now);
        if crate::bench::take_rebuild() {
            // Benchmark A/B override (or its removal) changed: rebuild capture + encoder from scratch.
            info!("bench: rebuilding capture + encoder (A/B override changed)");
            drop(enc.take());
            active = None;
            configured_target = None;
            cap.set_nv12_target(None);
            cap.reopen();
            last_frame = None;
            dirty = false;
            submitted_first = false;
            await_key = Some(Instant::now());
            sh.idr.store(true, Ordering::Relaxed);
            continue;
        }
        // Compute target cadence and minimum floor FPS before acquire so wait timeout stays aligned.
        let hevc_ok = sh.client_hevc.load(Ordering::Relaxed) && prefs.codec != CodecPref::H264;
        let sw_mode = prefs.encoder == EncoderPref::Sw || hw_exhausted(hevc_ok);
        let mut fps = sh.fps.load(Ordering::Relaxed).max(1);
        let client_max_fps = sh.client_max_fps.load(Ordering::Relaxed);
        if client_max_fps > 0 {
            fps = fps.min(client_max_fps);
        }
        let fps = if sw_mode { fps.min(crate::encode::SW_MAX_FPS) } else { fps };
        let floor_fps = sh.idle_fps.load(Ordering::Relaxed).min(fps);
        if seen_floor_fps != Some(floor_fps) {
            seen_floor_fps = Some(floor_fps);
            if floor_fps > 0 {
                debug!("video: minimum floor fps = {floor_fps} (target {fps} fps)");
            } else {
                debug!("video: minimum floor fps off (1 fps keepalive when static, target {fps} fps)");
            }
        }

        // Pipelined encoder (AMF): collect frames that finished meanwhile.
        // With the dedicated drain thread (`has_async_drain`), `poll_units(Duration::ZERO)` is a non-blocking
        // channel pop that never delays `SubmitInput`, so we always drain even when `frame_due` is true.
        // In legacy polling mode (`RV_AMF_DRAIN=0` / `gradient/G`), skip polling when `frame_due` is true.
        let min_interval = Duration::from_micros(1_000_000 / u64::from(fps));
        let async_drain = enc.as_ref().is_some_and(|e| e.has_async_drain());
        let mut in_flight = enc.as_ref().map_or(0, |e| e.in_flight());
        if in_flight > 0 {
            let frame_due = dirty && last_encode.elapsed() + (min_interval / 4).min(Duration::from_millis(2)) >= min_interval;
            if async_drain || !frame_due {
                let mut poll_err = None;
                if let Some(e) = enc.as_mut() {
                    match e.poll_units(Duration::ZERO) {
                        Ok(u) => stash.extend(u),
                        Err(err) => poll_err = Some((err, e.kind(), e.uses_d3d())),
                    }
                }
                if let Some((err, k, d3d)) = poll_err {
                    on_encoder_error!(err, k, d3d);
                    continue;
                }
                in_flight = enc.as_ref().map_or(0, |e| e.in_flight());
            }
        }
        if let Some(t) = await_key {
            // The IDR that ends the wait can itself be lost / skipped: re-request promptly until a real IDR goes out.
            if t.elapsed() >= Duration::from_millis(150) {
                await_key = Some(Instant::now());
                sh.idr.store(true, Ordering::Relaxed);
            }
        }
        if let Some(per) = periodic_idr {
            if last_key_out.elapsed() >= per {
                last_key_out = Instant::now();
                crate::health::on_periodic_idr();
                sh.idr.store(true, Ordering::Relaxed);
            }
        }
        if let Some(e) = enc.as_mut() {
            if !stash.is_empty() {
                // Verify actual encoder output size BEFORE forwarding any access unit so an internal
                // step-down (e.g. OpenH264 -> 1278x800) ALWAYS emits a matching VideoConfig + IDR first.
                if let Some(a) = active.as_mut() {
                    if let Some((ew, eh)) = e.encoded_size() {
                        if ew > 0 && eh > 0 && (ew != a.width || eh != a.height) {
                            warn!(
                                "video: encoder actual output size changed {}x{} -> {ew}x{eh}; emitting matching VideoConfig + IDR",
                                a.width, a.height
                            );
                            a.width = ew;
                            a.height = eh;
                            config_epoch = config_epoch.wrapping_add(1).max(1);
                            a.config_epoch = config_epoch;
                            await_key = Some(Instant::now());
                            if !stash.iter().any(|u| u.key) {
                                sh.idr.store(true, Ordering::Relaxed);
                            }
                            let _ = ev.send(VideoEvent::Active(*a));
                        }
                    }
                }
                let codec_flag = e.codec();
                let enc_kind = e.kind();
                let cur_a = active;
                let mut new_rc = None;
                for u in stash.drain(..) {
                    sup.on_output();
                    fail_streak = 0;
                    empty_since = None;
                    transient_reset_count = 0;
                    if enc_kind != EncoderKind::OpenH264 {
                        let since = *hw_output_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(5) {
                            hw_retry_count = 0;
                        }
                    }
                    let recv_at = Instant::now();
                    let dt = u.done.saturating_duration_since(u.submitted);
                    let pickup_ms = recv_at.saturating_duration_since(u.done).as_secs_f64() * 1000.0;
                    w_frames += 1;
                    w_bytes += u.data.len() as u64;
                    w_enc += dt;
                    crate::bench::on_encode(dt.as_secs_f64() * 1000.0, u.data.len(), u.key);
                    crate::bench::on_encode_pickup(pickup_ms);
                    if u.key {
                        last_key_out = Instant::now();
                        if await_key.take().is_some() {
                            info!("video: key frame produced; resuming delta frames");
                        }
                    } else if await_key.is_some() {
                        // Would reference a dropped frame or old VideoConfig: discard until a real IDR arrives.
                        crate::health::on_delta_discarded();
                        continue;
                    }
                    let ts_us = u.done.saturating_duration_since(start).as_micros() as u32;
                    if let Some(d) = bitstream_dump.as_mut() {
                        if !d.record(frame_id, u.key, &u.data, ts_us) {
                            bitstream_dump = None;
                        }
                    }
                    let (out_epoch, out_w, out_h, out_fps, out_bps) = cur_a.map_or(
                        (config_epoch.max(1), 0, 0, fps, 0),
                        |a| (a.config_epoch, a.width, a.height, a.fps, a.bitrate_bps),
                    );
                    let out = VideoOut {
                        frame_id,
                        ts_us,
                        key: u.key,
                        codec_flag,
                        config_epoch: out_epoch,
                        width: out_w,
                        height: out_h,
                        fps: out_fps,
                        bitrate_bps: out_bps,
                        data: u.data,
                        enq: Instant::now(),
                    };
                    frame_id = frame_id.wrapping_add(1);
                    last_sent = Instant::now();
                    if let Some(n) = rc_adapt.on_frame(last_sent, fps) {
                        new_rc = Some(n);
                    }
                    if tx.try_send(out).is_err() {
                        crate::bench::on_queue_drop();
                        crate::health::on_enc_dropped();
                        // Dropped an encoded frame (delta OR key): the chain is broken for everything after it.
                        // Force an IDR immediately and discard deltas until a real key frame arrives.
                        if await_key.is_none() {
                            warn!("video: encoded frame dropped (channel to the session loop full); forcing a key frame");
                        }
                        await_key = Some(Instant::now());
                        sh.idr.store(true, Ordering::Relaxed);
                    }
                }
                if let Some(new_fps) = new_rc {
                    match e.set_rate_control_fps(new_fps) {
                        Ok(true) => debug!("video: rate-control frame rate -> {new_fps} fps (delivered rate, target {fps})"),
                        Ok(false) => rc_adapt.unsupported = true,
                        Err(err) => {
                            warn!("video: rate-control frame rate update failed: {err}");
                            rc_adapt.unsupported = true;
                        }
                    }
                }
            }
        } else {
            stash.clear();
        }
        if in_flight > 0 && in_flight != logged_pipe_depth {
            logged_pipe_depth = in_flight;
            debug!("video: encoder frames in flight = {in_flight}");
        }

        // Encoder consumes NV12: have the capture convert the duplication surface straight to it
        // (no BGRA copy); `None` for MF / OpenH264 / not yet created.
        cap.set_nv12_target(enc.as_ref().and_then(|e| e.nv12_capture_size()));

        let locked = sh.locked.load(Ordering::Relaxed);
        // A frame is already waiting for its slot: do not acquire (and convert) another one that
        // would only replace it before it is encoded; sleep until it is due, then take the newest.
        if dirty && !locked && last_frame.is_some() && !sh.idr.load(Ordering::Relaxed) {
            let min_interval = Duration::from_micros(1_000_000 / u64::from(fps));
            let tol = (min_interval / 4).min(Duration::from_millis(2));
            let el = last_encode.elapsed();
            if el + tol < min_interval {
                let cap_sleep = if async_drain && in_flight > 0 { Duration::from_millis(1) } else { Duration::from_millis(2) };
                std::thread::sleep((min_interval - el).min(cap_sleep));
                continue;
            }
        }
        let acquired = if locked {
            // Lock screen / secure desktop: nothing can be captured. Keep the last frame flowing.
            std::thread::sleep(Duration::from_millis(8));
            None
        } else {
            // A frame still in the encoder: keep acquire short so its output is forwarded promptly.
            let wait_ms = acquire_wait_ms(fps, floor_fps, dirty, last_encode.elapsed());
            let wait_ms = if in_flight > 0 { wait_ms.min(1) } else { wait_ms };
            cap.acquire(wait_ms).unwrap_or(None)
        };
        if cap.take_reset_flag() {
            // Desktop switched (Winlogon <-> Default / UAC) or DXGI reopened on a new ID3D11Device:
            // drop any stale frame tied to the previous device, reset CPU-fallback grace timer and
            // transient blocks so AMF HEVC is preserved across desktop switches, and request an IDR.
            last_frame = None;
            dirty = false;
            ready_since = Some(Instant::now());
            desktop_switch_at = Some(Instant::now());
            clear_transient_blocks();
            sup = HwSupervisor::new();
            first_input = None;
            accepted_inputs = 0;
            fail_streak = 0;
            empty_since = None;
            transient_reset_count = 0;
            hw_retry_count = 0;
            sh.idr.store(true, Ordering::Relaxed);
        }
        if let Some(f) = acquired {
            last_frame = Some(f);
            dirty = true;
            frame_fresh_at = Some(Instant::now());
        }
        let r = cap.desktop_rect();
        if let Ok(mut g) = sh.cap_rect.lock() {
            if *g != r && r.width() > 0 && r.height() > 0 {
                *g = r;
            }
        }
        let rs_cur = ready_since.unwrap_or(rs);
        if last_frame.is_none() && (locked || rs_cur.elapsed() > DESKTOP_SWITCH_GRACE) {
            // Nothing captured yet (locked at start, or capture failing): send black so the client does not time out.
            let (w, h) = ((r.width().max(2) as u32) & !1, (r.height().max(2) as u32) & !1);
            last_frame = Some(CapturedFrame::from_bgra(w, h, vec![0u8; (w * h * 4) as usize]));
            dirty = true;
        }
        let Some(frame) = last_frame.as_ref() else { continue };

        let want_idr = sh.idr.load(Ordering::Relaxed);
        let elapsed = last_encode.elapsed();
        let pacing = evaluate_video_pacing(
            fps,
            floor_fps,
            dirty,
            elapsed,
            last_sent.elapsed(),
            want_idr,
        );
        if !pacing.encode_now {
            if dirty {
                let rem = pacing.min_interval.saturating_sub(elapsed).min(Duration::from_millis(2));
                if !rem.is_zero() {
                    std::thread::sleep(rem);
                }
            }
            continue;
        }

        // (Re)configure the encoder when settings, capture size, D3D device, or GPU availability changed.
        let gen = sh.cfg_gen.load(Ordering::SeqCst);
        let (nw, nh) = (frame.width, frame.height);
        let rw = sh.width.load(Ordering::Relaxed);
        let rh = sh.height.load(Ordering::Relaxed);
        let (eff_rw, eff_rh) = if rw == 0 && rh == 0 {
            (sh.client_max_w.load(Ordering::Relaxed), sh.client_max_h.load(Ordering::Relaxed))
        } else {
            (rw, rh)
        };
        let (tw, th) = fit_size(nw, nh, eff_rw, eff_rh);
        let (tw, th) = (tw & !1, th & !1);
        let (tw, th) = if sw_mode { let c = cap_software(tw, th, fps); (c.0, c.1) } else { (tw, th) };
        let q = sh.quality.load(Ordering::Relaxed) as u8;
        let over = sh.bitrate_override_bps.load(Ordering::Relaxed);
        // LAN congestion control scales the user's target down (never above it); 100 = unchanged.
        let rate_pct = sh.lan_rate_pct.load(Ordering::Relaxed).clamp(20, 100) as u64;
        let bitrate_for = |c: rv_session::Codec| -> u32 {
            let b = if over > 0 {
                over
            } else {
                slider_to_bitrate(q, tw, th, fps, c).clamp(300_000, 400_000_000) as u32
            };
            if rate_pct < 100 {
                ((b as u64 * rate_pct / 100) as u32).max(300_000)
            } else {
                b
            }
        };
        let eff_codec = if prefs.codec == CodecPref::Auto && !sh.client_hevc.load(Ordering::Relaxed) {
            CodecPref::H264
        } else {
            prefs.codec
        };
        let codec_mismatch = eff_codec == CodecPref::H264
            && enc.as_ref().is_some_and(|e| e.codec() == rv_proto::codec_flags::CODEC_H265);
        let gpu_frame = is_gpu_frame(frame);
        let frame_device_id = frame.device_id();
        let gpu_upgraded = enc.is_some() && gpu_frame && !enc_from_gpu && !sw_mode && prefs.encoder != EncoderPref::Sw;
        let gpu_downgraded = enc.is_some() && enc_from_gpu && !gpu_frame;
        let device_changed = enc.is_some() && enc_from_gpu && gpu_frame && frame_device_id != enc_device_id;
        let hw_recovery_due = enc.as_ref().is_some_and(|e| e.kind() == EncoderKind::OpenH264)
            && gpu_frame
            && prefs.encoder != EncoderPref::Sw
            && !hw_exhausted(hevc_ok)
            && hw_retry_count < 3
            && last_hw_retry.is_none_or(|t| t.elapsed() >= ENCODER_BLOCK_TTL * (1u32 << hw_retry_count.min(2)));
        if gpu_upgraded {
            info!("video: DXGI GPU frame arrived; upgrading encoder from CPU init to GPU zero-copy");
        } else if device_changed {
            info!("video: DXGI D3D11 device changed (desktop switch / reset); rebuilding GPU encoder cleanly");
        } else if gpu_downgraded {
            info!("video: capture switched to CPU/GDI fallback; rebuilding encoder for CPU input");
        } else if hw_recovery_due {
            info!("video: HW encoder cooldown expired; retrying hardware encoder from OpenH264 fallback");
        }
        // Structural changes require tearing down and recreating the encoder; FPS/bitrate-only
        // changes are applied in-place via `encoder.update_rate(fps, bitrate_bps)` without rebuild.
        let structural_changed = codec_mismatch
            || gpu_upgraded
            || gpu_downgraded
            || device_changed
            || hw_recovery_due
            || configured_target != Some((tw, th));
        let rate_changed = active.is_some_and(|a| a.fps != fps);
        if enc.is_none() || structural_changed || rate_changed || gen != seen_gen {
            seen_gen = gen;
            let mut applied_live = false;
            if let (Some(e), Some(a)) = (enc.as_mut(), active.as_mut()) {
                if !structural_changed {
                    let b = bitrate_for(e.kind().slider_codec());
                    if a.fps == fps && b == a.bitrate_bps {
                        applied_live = true;
                    } else if a.fps != fps {
                        if e.update_rate(fps, b) {
                            a.fps = fps;
                            a.bitrate_bps = b;
                            applied_live = true;
                            rc_adapt = RcFpsAdapter::new(fps, Instant::now());
                            info!("encoder: rate -> {} fps, {} kbps (live, no rebuild)", fps, b / 1000);
                            let _ = ev.send(VideoEvent::RateUpdate { fps, bitrate_bps: b });
                        }
                    } else if matches!(e.set_bitrate(b), Ok(true)) {
                        a.bitrate_bps = b;
                        applied_live = true;
                        info!("encoder: bitrate -> {} kbps (live)", b / 1000);
                        let _ = ev.send(VideoEvent::Bitrate(b));
                    }
                }
            }
            if !applied_live {
                if gpu_upgraded || device_changed {
                    clear_transient_blocks();
                }
                if hw_recovery_due {
                    hw_retry_count = hw_retry_count.saturating_add(1);
                    last_hw_retry = Some(Instant::now());
                }
                if let Some(sz) = frame.nv12_size() {
                    if sz != (tw, th) {
                        // The retained frame was converted to NV12 for the previous encode size: it
                        // cannot seed an encoder of the new size. Re-open the duplication, which
                        // delivers the whole current screen again as a BGRA frame.
                        info!("video: encode size {}x{} -> {tw}x{th}: re-capturing a BGRA frame", sz.0, sz.1);
                        drop(enc.take());
                        active = None;
                        configured_target = None;
                        cap.set_nv12_target(None);
                        cap.reopen();
                        last_frame = None;
                        dirty = false;
                        continue;
                    }
                }
                drop(enc.take());
                let cfg = EncoderConfig { width: tw, height: th, fps, bitrate_bps: 0, reliable_link: sh.reliable_link.load(Ordering::Relaxed) };
                let mut log = |m: &str| info!("{m}");
                match create_encoder(eff_codec, if sw_mode { EncoderPref::Sw } else { prefs.encoder }, cfg, frame, &bitrate_for, &mut log) {
                    Ok(e) => {
                        let (actual_w, actual_h) = e
                            .encoded_size()
                            .filter(|&(w, h)| w > 0 && h > 0)
                            .unwrap_or((tw, th));
                        config_epoch = config_epoch.wrapping_add(1).max(1);
                        let a = ActiveEnc {
                            kind: e.kind(),
                            width: actual_w,
                            height: actual_h,
                            fps,
                            bitrate_bps: bitrate_for(e.kind().slider_codec()),
                            config_epoch,
                        };
                        info!(
                            "encoder active: {} {}x{}@{} {} kbps (epoch={})",
                            a.kind.name(),
                            actual_w,
                            actual_h,
                            fps,
                            a.bitrate_bps / 1000,
                            config_epoch
                        );
                        // Self-healing: gradual intra refresh when the encoder runs one, else a periodic IDR
                        // (only at a bitrate that can afford it), else nothing but RequestIdr / gap detection.
                        let (mech, period) = match e.intra_refresh_cycle() {
                            Some(c) => (crate::health::Mechanism::IntraRefresh { cycle_frames: c }, None),
                            None => match crate::health::periodic_idr_period(a.bitrate_bps) {
                                Some(d) => (crate::health::Mechanism::PeriodicIdr { secs: d.as_secs() as u32 }, Some(d)),
                                None => (crate::health::Mechanism::None, None),
                            },
                        };
                        crate::health::set_mechanism(mech);
                        info!("resilience: self-healing mechanism = {}", mech.describe());
                        periodic_idr = period;
                        last_key_out = Instant::now();
                        submitted_first = false;
                        await_key = Some(Instant::now());
                        sh.codec_flag.store(e.codec() as u32, Ordering::SeqCst);
                        enc_from_gpu = gpu_frame;
                        enc_device_id = frame_device_id;
                        configured_target = Some((tw, th));
                        active = Some(a);
                        enc = Some(e);
                        empty_since = None;
                        sup = HwSupervisor::new();
                        first_input = None;
                        accepted_inputs = 0;
                        hw_output_since = None;
                        rc_adapt = RcFpsAdapter::new(fps, Instant::now());
                        sh.idr.store(true, Ordering::Relaxed);
                        let _ = ev.send(VideoEvent::Active(a));
                    }
                    Err(e) if frame.nv12_size().is_some() => {
                        // Only AMF can consume a capture-converted NV12 frame; anything else needs BGRA.
                        warn!("video: encoder cannot start from a pre-converted NV12 frame ({e}); re-capturing a BGRA frame");
                        active = None;
                        configured_target = None;
                        cap.set_nv12_target(None);
                        cap.reopen();
                        last_frame = None;
                        dirty = false;
                        continue;
                    }
                    Err(e) => {
                        let _ = ev.send(VideoEvent::Fatal(format!("encoder init failed: {e}")));
                        return;
                    }
                }
            }
        }
        let Some(e) = enc.as_mut() else { continue };

        let force = sh.idr.swap(false, Ordering::Relaxed) || !submitted_first;
        let t0 = Instant::now();
        if crate::bench::active() {
            match frame_fresh_at.take() {
                Some(at) => crate::bench::on_stage(crate::bench::Stage::LoopSched, t0.saturating_duration_since(at).as_secs_f64() * 1000.0),
                None => crate::bench::on_repeat(),
            }
        }
        let r = e.encode_units(frame, force);
        // An encoder that refused the frame (input full / stalled) did not encode it: keep it dirty so it is
        // submitted again at the next slot, and never lose a `force_idr` request on a skipped input.
        let skipped = e.take_skipped();
        dirty = skipped;
        if skipped && force {
            sh.idr.store(true, Ordering::Relaxed);
        }
        if r.is_ok() && !skipped {
            submitted_first = true;
            first_input.get_or_insert(t0);
            accepted_inputs = accepted_inputs.saturating_add(1);
        }
        // Pace from the start of the frame so the encode time is not added as an idle penalty.
        last_encode = t0;
        let (k, d3d) = (e.kind(), e.uses_d3d());
        match r {
            Ok(units) if !units.is_empty() => stash.extend(units),
            Ok(_) => {
                // Pipelined: the frame is simply still in flight (its IDR is not lost).
                let pending = e.in_flight() > 0;
                on_encoder_empty!(k, d3d, force && !pending);
            }
            Err(err) => on_encoder_error!(err, k, d3d),
        }
        let el = w_start.elapsed();
        if el >= Duration::from_secs(1) {
            let s = el.as_secs_f64();
            let _ = ev.send(VideoEvent::Stats {
                fps: w_frames as f64 / s,
                kbps: (w_bytes as f64 * 8.0 / 1000.0 / s) as u64,
                encode_ms: if w_frames > 0 { w_enc.as_secs_f64() * 1000.0 / w_frames as f64 } else { 0.0 },
            });
            (w_start, w_frames, w_bytes, w_enc) = (Instant::now(), 0, 0, Duration::ZERO);
        }
    }
}

fn audio_thread(audio_device: Option<String>, start: Instant, sh: Arc<Shared>, tx: SyncSender<AudioOut>) {
    crate::winperf::mmcss_audio_this_thread();
    const AUDIO_IDLE_DROP: Duration = Duration::from_secs(3);
    let mut enc = match OpusFrameEncoder::new(128_000) {
        Ok(e) => e,
        Err(e) => return warn!("audio: opus init failed: {e}"),
    };
    let (mut seq, mut pcm) = (0u16, Vec::new());
    let mut backoff = Duration::from_secs(1);
    let mut warn_gate = WarnGate::new();
    while !sh.stop.load(Ordering::Relaxed) {
        // Suspend audio loopback completely while 0 clients are active (~0% CPU).
        if !sh.ready.load(Ordering::Relaxed) || sh.paused.load(Ordering::Relaxed) {
            sh.wait_wake(Duration::from_millis(500));
            continue;
        }
        let mut cap = match LoopbackCapture::new(audio_device.as_deref()) {
            Ok(c) => {
                if let Some(n) = warn_gate.recovered() {
                    info!("audio: loopback capture active (recovered after {n} retries)");
                }
                backoff = Duration::from_secs(1);
                c
            }
            Err(e) => {
                let msg = format!("audio: waiting for loopback device ({e})");
                if warn_gate.should_log(&msg) {
                    warn!("{msg}");
                }
                let deadline = Instant::now() + backoff;
                while Instant::now() < deadline && !sh.stop.load(Ordering::Relaxed) {
                    sh.wait_wake(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        let mut idle_since: Option<Instant> = None;
        while !sh.stop.load(Ordering::Relaxed) {
            pcm.clear();
            if let Err(e) = cap.wait_and_poll(&mut pcm, &sh.stop) {
                let msg = format!("audio: capture interrupted ({e}); re-initializing");
                if warn_gate.should_log(&msg) {
                    warn!("{msg}");
                }
                break;
            }
            if !sh.ready.load(Ordering::Relaxed) || sh.paused.load(Ordering::Relaxed) {
                if idle_since.get_or_insert_with(Instant::now).elapsed() >= AUDIO_IDLE_DROP {
                    break; // release WASAPI loopback until a client connects/resumes
                }
                continue;
            }
            idle_since = None;
            if pcm.is_empty() {
                continue;
            }
            let vol = sh.audio_volume.load(Ordering::Relaxed);
            let muted = sh.audio_muted.load(Ordering::Relaxed);
            crate::audio::apply_gain(&mut pcm, vol, muted);
            match enc.push(&pcm) {
                Ok(pkts) => {
                    for p in pkts {
                        let out = AudioOut { seq, ts_us: start.elapsed().as_micros() as u32, payload: p };
                        seq = seq.wrapping_add(1);
                        let _ = tx.try_send(out); // audio: drop on overflow, never block
                    }
                }
                Err(e) => warn!("audio: encode error: {e}"),
            }
        }
    }
}

/// While a client is connected: keep Windows awake (no sleep / display off /
/// screen saver), nudge the idle timer, re-apply SudoVDA after Winlogon -> Default
/// login transitions, and publish whether the desktop is locked.
fn session_monitor_thread(
    sh: Arc<Shared>,
    vdd: Option<Arc<Mutex<crate::sudovda::SudoVdaMonitor>>>,
    virtual_primary: bool,
) {
    let mut awake = false;
    let mut last_nudge = Instant::now();
    let mut last_heartbeat = Instant::now();
    // SYSTEM: this is the one thread that logs "desktop: Default -> Winlogon"; it also follows
    // the input desktop so the idle nudge below reaches it.
    let mut follower = crate::session_state::DesktopFollower::new("monitor", Duration::from_millis(250), true);
    let system = follower.active();
    let mut prev_desktop: Option<String> = None;
    let mut pending_vdd_reapply: Option<Instant> = None;
    while !sh.stop.load(Ordering::Relaxed) {
        if control::json_mode() && last_heartbeat.elapsed() >= Duration::from_secs(4) {
            last_heartbeat = Instant::now();
            control::emit(&serde_json::json!({"event": "heartbeat"}));
        }
        if follower.poll() {
            let now_name = follower.current_name().map(str::to_string);
            let left_locked = prev_desktop
                .as_deref()
                .is_some_and(crate::session_state::is_locked_desktop_name)
                && now_name
                    .as_deref()
                    .is_some_and(|n| !crate::session_state::is_locked_desktop_name(n));
            if left_locked && vdd.is_some() {
                // Give Windows ~500 ms to apply the logged-in user's CCD display profile,
                // then re-assert SudoVDA's 120 Hz mode and primary status.
                pending_vdd_reapply = Some(Instant::now() + Duration::from_millis(500));
            }
            prev_desktop = now_name;
        }
        if let Some(at) = pending_vdd_reapply {
            if Instant::now() >= at {
                pending_vdd_reapply = None;
                if let Some(ref vdd_arc) = vdd {
                    if let Ok(mut guard) = vdd_arc.lock() {
                        if guard.reapply(virtual_primary) {
                            let name = guard.gdi_name().to_string();
                            if let Ok(mut p) = sh.preferred_output.lock() {
                                *p = Some(name);
                            }
                            sh.idr.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        let ready = sh.ready.load(Ordering::Relaxed);
        if ready != awake {
            awake = ready;
            crate::session_state::set_keep_awake(awake);
            info!("power: {}", if awake { "giữ máy và màn hình luôn bật khi đang chia sẻ" } else { "thôi giữ máy thức" });
        } else if awake && last_nudge.elapsed() >= Duration::from_secs(20) {
            crate::session_state::set_keep_awake(true); // re-assert
        }
        // As SYSTEM the lock screen is capturable and controllable: never treated as "locked".
        let locked = ready && !system && crate::session_state::desktop_locked();
        if sh.locked.swap(locked, Ordering::Relaxed) != locked {
            if locked {
                warn!("session: màn hình đang khóa / secure desktop; không thể ghi hình hay điều khiển cho tới khi mở khóa");
            } else {
                info!("session: đã mở khóa màn hình");
            }
        }
        if awake && !locked && last_nudge.elapsed() >= Duration::from_secs(30) {
            last_nudge = Instant::now();
            crate::session_state::nudge_idle();
        }
        std::thread::sleep(Duration::from_millis(if system { 250 } else { 500 }));
    }
    crate::session_state::set_keep_awake(false);
}

/// Polls the mouse cursor and forwards shape / position changes.
fn cursor_thread(sh: Arc<Shared>, tx: Sender<CursorUpdate>) {
    {
        // Text-input focus detector (own COM STA thread); shares the cursor channel.
        let (sh2, tx2) = (sh.clone(), tx.clone());
        std::thread::spawn(move || {
            crate::winperf::eco_qos_this_thread("textfocus");
            crate::textfocus::run(
                || sh2.stop.load(Ordering::Relaxed),
                // No UIA polling while the client is gone or has the video paused (backgrounded).
                || sh2.ready.load(Ordering::Relaxed) && !sh2.paused.load(Ordering::Relaxed),
                || sh2.cap_rect.lock().map(|g| *g).unwrap_or_default(),
                tx2,
            )
        });
    }
    let mut tracker = CursorTracker::new();
    let mut idle_polls = 0u32;
    let mut last_rect = crate::Rect::default();
    let mut scale = 1.0f64;
    // SYSTEM: the cursor of the input desktop (lock screen) is only readable from that desktop.
    let mut follower = crate::session_state::DesktopFollower::new("cursor", Duration::from_millis(100), false);
    while !sh.stop.load(Ordering::Relaxed) {
        if follower.poll() {
            tracker.reset(); // shapes / handles differ per desktop
        }
        if !sh.ready.load(Ordering::Relaxed) || sh.paused.load(Ordering::Relaxed) {
            if !sh.ready.load(Ordering::Relaxed) {
                tracker.reset(); // the next client gets shape + position again
            }
            sh.wait_wake(Duration::from_millis(500));
            continue;
        }
        if sh.cursor_reset.swap(false, Ordering::Relaxed) {
            tracker.reset();
        }
        let rect = sh.cap_rect.lock().map(|g| *g).unwrap_or_default();
        if rect != last_rect {
            last_rect = rect;
            let ns = crate::cursor::monitor_dpi_scale(rect);
            if (ns - scale).abs() > 1e-6 {
                info!("cursor: DPI scale vs system DPI {scale:.2} -> {ns:.2}");
                scale = ns;
                tracker.reset(); // re-render the shape at the new scale
            }
        }
        let updates = crate::cursor::poll(&mut tracker, rect, scale, Instant::now());
        // 4 ms while the pointer moves; 8 ms once it has been still for ~0.5 s (halves the wakeups).
        idle_polls = if updates.is_empty() { idle_polls.saturating_add(1) } else { 0 };
        for u in updates {
            if tx.send(u).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(if idle_polls > 125 { 8 } else { 4 }));
    }
}

// --------------------------------------------------------------------------
// device list + stdin helpers
// --------------------------------------------------------------------------

fn adb_serials() -> Vec<String> {
    let mut cmd = std::process::Command::new("adb");
    cmd.arg("devices");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let Ok(out) = cmd.output() else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            match (p.next(), p.next()) {
                (Some(s), Some("device")) => Some(s.to_string()),
                _ => None,
            }
        })
        .collect()
}

fn vendor_name(vid: u16) -> &'static str {
    match vid {
        0x04E8 => "Samsung",
        0x18D1 => "Google",
        0x2717 => "Xiaomi",
        0x12D1 => "Huawei",
        0x22B8 => "Motorola",
        0x2A70 => "OnePlus",
        0x1004 => "LG",
        0x0FCE => "Sony",
        0x0BB4 => "HTC",
        0x0B05 => "ASUS",
        0x22D9 => "OPPO",
        0x17EF => "Lenovo",
        _ => "USB",
    }
}

/// Best available display name for a normal-mode candidate.
fn candidate_name(c: &aoa::Candidate) -> String {
    match (&c.manufacturer, &c.product) {
        (Some(m), Some(p)) if !p.starts_with(m.as_str()) => format!("{m} {p}"),
        (_, Some(p)) => p.clone(),
        (Some(m), None) => m.clone(),
        _ => format!("{} {:04x}:{:04x}", vendor_name(c.vid), c.vid, c.pid),
    }
}

/// `last_name` remembers the last normal-mode device name so the same device
/// keeps it after it re-enumerates as an accessory (18D1:2D00).
fn list_devices_with(
    scan_all: bool,
    link_open: bool,
    probe_accessory: bool,
    adb: &[String],
    peer_name: Option<&str>,
    last_name: &mut Option<String>,
) -> Vec<DeviceItem> {
    let mut v = Vec::new();
    for c in aoa::list_candidates_opts(scan_all, probe_accessory).unwrap_or_default() {
        let acc = c.is_accessory();
        let name = if acc {
            peer_name.map(str::to_string).or_else(|| last_name.clone()).unwrap_or_else(|| "Thiết bị Android".to_string())
        } else {
            let n = candidate_name(&c);
            if c.can_open && c.product.is_some() {
                *last_name = Some(n.clone());
            }
            n
        };
        v.push(DeviceItem {
            kind: "usb".into(),
            name,
            serial: format!("{}-{}", c.bus, c.address),
            vid: c.vid,
            pid: c.pid,
            accessory: acc,
            driver_ok: c.can_open,
            connected: acc && link_open,
        });
    }
    // `adb devices` spawns a process (and may start the adb server): the caller passes serials it
    // fetched itself (rarely, and never while a session is streaming).
    for s in adb.iter().cloned() {
        v.push(DeviceItem { kind: "adb".into(), name: format!("adb {s}"), serial: s, vid: 0, pid: 0, accessory: false, driver_ok: true, connected: false });
    }
    v
}

/// Both mode: the connected Wi-Fi client as a device row (`kind: "lan"`).
fn lan_device_item(sh: &Shared) -> Option<DeviceItem> {
    let (name, addr) = sh.lan_peer_name.lock().ok()?.clone()?;
    Some(DeviceItem { kind: "lan".into(), name, serial: addr, vid: 0, pid: 0, accessory: false, driver_ok: true, connected: true })
}

/// One-shot device scan for the GUI. The GUI process must call this ONLY while
/// no host worker runs (it opens devices to read strings / test the driver);
/// while the worker runs the GUI uses the worker's `devices` events instead.
pub fn scan_devices(last_name: &mut Option<String>) -> Vec<DeviceItem> {
    list_devices_with(false, false, true, &adb_serials(), None, last_name)
}

fn list_devices(scan_all: bool, sh: &Shared, adb: &[String], last_name: &mut Option<String>) -> Vec<DeviceItem> {
    let peer_name = sh.peer_name.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let link_open = sh.usb_link_open.load(Ordering::Relaxed);
    let mut v = list_devices_with(scan_all, link_open, !link_open, adb, peer_name.as_deref(), last_name);
    let has_accessory = v.iter().any(|d| d.accessory);
    if !has_accessory {
        sh.usb_aoa_driver_broken.store(false, Ordering::Relaxed);
        sh.usb_aoa_access_fails.store(0, Ordering::Relaxed);
    } else if !link_open && sh.usb_aoa_driver_broken.load(Ordering::Relaxed) {
        for d in &mut v {
            if d.accessory {
                d.driver_ok = false;
            }
        }
    }
    v.extend(lan_device_item(sh));
    v
}

/// Device poll period while no session is streaming (list shown in the GUI).
const DEVICES_IDLE_POLL: Duration = Duration::from_secs(2);
/// While a client streams, the list only matters for the GUI row of the live device: poll rarely.
const DEVICES_STREAMING_POLL: Duration = Duration::from_secs(10);
/// `adb devices` (a process spawn) is refreshed at most this often, and never while streaming.
const ADB_REFRESH: Duration = Duration::from_secs(10);

fn devices_thread(scan_all: bool, sh: Arc<Shared>) {
    crate::winperf::eco_qos_this_thread("devices");
    let mut last: Option<Vec<DeviceItem>> = None;
    let mut last_name: Option<String> = None;
    let mut adb_cache: Vec<String> = Vec::new();
    let mut adb_at: Option<Instant> = None;
    while !sh.stop.load(Ordering::Relaxed) {
        let streaming = sh.usb_link_open.load(Ordering::Relaxed) || sh.ready.load(Ordering::Relaxed);
        if !streaming && adb_at.is_none_or(|t| t.elapsed() >= ADB_REFRESH) {
            adb_cache = adb_serials();
            adb_at = Some(Instant::now());
        }
        let items = list_devices(scan_all, &sh, &adb_cache, &mut last_name);
        sh.usb_present.store(items.iter().any(|d| d.kind != "lan"), Ordering::Relaxed);
        if last.as_ref() != Some(&items) {
            if control::json_mode() {
                control::emit(&control::devices_json(&items));
            }
            info!("devices: {}", if items.is_empty() { "none".to_string() } else { items.iter().map(|d| format!("{} [{:04x}:{:04x} driver_ok={}]", d.name, d.vid, d.pid, d.driver_ok)).collect::<Vec<_>>().join(", ") });
            last = Some(items);
        }
        let poll = if sh.usb_link_open.load(Ordering::Relaxed) || sh.ready.load(Ordering::Relaxed) {
            DEVICES_STREAMING_POLL
        } else {
            DEVICES_IDLE_POLL
        };
        let ticks = (poll.as_millis() / 50) as u32;
        for _ in 0..ticks {
            if sh.stop.load(Ordering::Relaxed) || sh.dev_refresh.swap(false, Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn stdin_thread(tx: Sender<Command>, sh: Arc<Shared>) {
    use std::io::BufRead;
    let stop = |tx: &Sender<Command>| {
        sh.set_stop();
        let _ = tx.send(Command::Stop);
        // Main may be blocked in a link open (up to ~30 s): do not hang the GUI.
        std::thread::sleep(Duration::from_secs(2));
        std::process::exit(0);
    };
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match control::parse_command(&line) {
            Ok(Command::Stop) => stop(&tx),
            Ok(c) => {
                let _ = tx.send(c);
            }
            Err(e) => warn!("stdin: {e}"),
        }
    }
    // GUI went away: do not linger as an orphan.
    stop(&tx);
}

// --------------------------------------------------------------------------
// host context + session loop
// --------------------------------------------------------------------------

enum End {
    Stop,
    Reopen,
}

struct Ctx {
    args: Args,
    sh: Arc<Shared>,
    kp: Keypair,
    /// LAN PIN (shown to the user).
    otp: String,
    /// Persistent per-user 8-digit pairing token for USB: AOA serial and session OTP.
    usb_token: String,
    lan: Option<LanHandle>,
    /// Live ADB reverse connection accepted while evicting a silent AOA slot in single-transport mode.
    pending_adb: Option<UsbDatagramLink>,
    injector: Option<WinInjector>,
    vrx: Receiver<VideoOut>,
    arx: Receiver<AudioOut>,
    evrx: Receiver<VideoEvent>,
    cmdrx: Receiver<Command>,
    curx: Receiver<CursorUpdate>,
    active: Option<ActiveEnc>,
    rtt_us: Option<u32>,
    decode_us: Option<u32>,
    last_video_kbps: u64,
    // last status, so `new_otp` can re-emit it
    state: State,
    link: &'static str,
    peer: Option<String>,
    message: String,
    usb_backoff_until: Instant,
    /// Set when an open USB/adb link broke (e.g. USB-C power-role swap re-enumerates the
    /// device): while set we poll the device every ~200 ms and re-run the AOA switch, for
    /// unlimited time (never falls back to LAN once a USB session existed; only Stop ends it), without touching the virtual display or the video worker.
    usb_lost_at: Option<Instant>,
    /// Both mode: per-client summary appended to every `status` event (`clients`); empty otherwise.
    clients_json: Vec<serde_json::Value>,
    /// Virtual microphone pipeline (Jitter Buffer + Opus decode + Drift Compensator + VB-CABLE sink).
    mic: Arc<crate::mic::MicRuntime>,
}

impl Ctx {
    /// Session OTP for a link: the pairing token over USB, explicit `--otp` if set, or open LAN OTP.
    fn otp_for(&self, link: &str) -> String {
        if link == "usb" {
            self.usb_token.clone()
        } else if self.args.otp.is_some() {
            self.otp.clone()
        } else {
            "000000".to_string()
        }
    }
}

/// What a command asks the session loop to do.
enum Action {
    None,
    Stop,
    NewOtp,
}

impl Ctx {
    fn set_status(&mut self, state: State, link: &'static str, peer: Option<String>, message: &str) {
        self.state = state;
        self.link = link;
        self.peer = peer;
        self.message = message.to_string();
        self.emit_status();
    }

    fn emit_status(&self) {
        info!("status: {} link={} peer={:?} otp={} - {}", self.state.as_str(), self.link, self.peer, self.otp, self.message);
        self.emit_status_quiet();
    }

    fn emit_status_quiet(&self) {
        if control::json_mode() {
            let mut v = control::status_json(self.state, self.link, self.peer.as_deref(), &self.otp, &self.message);
            if !self.clients_json.is_empty() {
                v["clients"] = serde_json::Value::Array(self.clients_json.clone());
            }
            // Additive fields (older GUIs ignore them): Wi-Fi health for the status screen.
            if let Some(e) = self.sh.lan_error.lock().ok().and_then(|g| g.clone()) {
                v["lan_error"] = serde_json::Value::String(e);
            }
            v["lan_ips"] = serde_json::json!(rv_transport::discovery::beacon_ifaces()
                .iter()
                .map(|i| format!("{} ({})", i.ip, i.name))
                .collect::<Vec<_>>());
            v["lan_pairing"] = serde_json::Value::String(if self.sh.lan_open.load(Ordering::Relaxed) { "open".into() } else { "pin".into() });
            v["build"] = serde_json::Value::String(crate::sysinfo::GIT_SHA.to_string());
            v["mic"] = self.mic.status_json();
            control::emit(&v);
        }
    }

    fn apply(&mut self, cmd: Command) -> Action {
        let sh = &self.sh;
        match cmd {
            Command::SetQuality(q) => {
                sh.quality.store(q as u32, Ordering::Relaxed);
                sh.bitrate_override_bps.store(0, Ordering::Relaxed);
                sh.bump();
                info!("quality -> {q}");
            }
            Command::SetFps(f) => {
                sh.fps.store(f, Ordering::Relaxed);
                sh.bump();
                info!("fps -> {f}");
            }
            Command::SetIdleFps(f) => {
                sh.idle_fps.store(f, Ordering::Relaxed);
                info!("idle fps -> {}", if f == 0 { "off".to_string() } else { f.to_string() });
            }
            Command::SetAudio { muted, volume } => {
                sh.audio_muted.store(muted, Ordering::Relaxed);
                sh.audio_volume.store(volume.min(200), Ordering::Relaxed);
                info!("audio -> {}% muted={muted}", volume.min(200));
            }
            Command::SetMic { mode, muted, aec } => {
                let changed = self.mic.apply_set_mic(mode.as_deref(), muted, aec.as_deref());
                info!("mic -> mode={mode:?} muted={muted:?} aec={aec:?} (changed={changed})");
                self.emit_status();
            }
            Command::SetResolution { width, height } => {
                sh.width.store(width, Ordering::Relaxed);
                sh.height.store(height, Ordering::Relaxed);
                sh.bump();
                if width == 0 && height == 0 {
                    info!("resolution -> native (theo thiết bị nhận)");
                } else {
                    info!("resolution -> {width}x{height}");
                }
            }
            Command::ResetDisplay => {
                if let Some(p) = client_mode_path() {
                    let _ = std::fs::remove_file(&p);
                }
                RESET_DISPLAY_PENDING.store(true, Ordering::SeqCst);
                info!("vdd: reset màn hình ảo: bỏ kích thước cũ, sẽ tạo lại theo thiết bị ở lần kết nối kế tiếp");
            }
            Command::RequestIdr => {
                sh.idr.store(true, Ordering::Relaxed);
                sh.cursor_reset.store(true, Ordering::Relaxed);
            }
            Command::RequestLog => {
                sh.log_request.store(true, Ordering::SeqCst);
            }
            Command::Bench(b) => {
                if let Some(a) = self.active {
                    crate::bench::note("stream.encoder", a.kind.name());
                    crate::bench::note("stream.size", format!("{}x{}", a.width, a.height));
                    crate::bench::note("stream.fps", a.fps.to_string());
                    crate::bench::note("stream.target_kbps", (a.bitrate_bps / 1000).to_string());
                }
                crate::bench::note("settings.game_priority", crate::winperf::game_priority().to_string());
                crate::bench::note("settings.idle_fps", sh.idle_fps.load(Ordering::Relaxed).to_string());
                let r = sh.cap_rect.lock().map(|g| *g).unwrap_or_default();
                crate::bench::handle(b, [r.left, r.top, r.right, r.bottom], self.link);
            }
            Command::NewOtp => {
                self.otp = control::random_otp();
                self.emit_status();
                return Action::NewOtp;
            }
            Command::Connect { serial } => {
                info!("connect requested (device {serial:?}): retrying USB now");
                self.usb_backoff_until = Instant::now();
                sh.usb_aoa_driver_broken.store(false, Ordering::Relaxed);
                sh.usb_aoa_access_fails.store(0, Ordering::Relaxed);
                sh.usb_kick.store(true, Ordering::Relaxed);
                sh.dev_refresh.store(true, Ordering::Relaxed);
            }
            Command::Stop => {
                sh.set_stop();
                return Action::Stop;
            }
        }
        Action::None
    }

    /// Drains GUI commands; `Some(End::Stop)` if stop was requested.
    fn poll_commands(&mut self) -> (bool, bool) {
        let (mut stop, mut otp) = (false, false);
        while let Ok(c) = self.cmdrx.try_recv() {
            match self.apply(c) {
                Action::Stop => stop = true,
                Action::NewOtp => otp = true,
                Action::None => {}
            }
        }
        (stop, otp)
    }

    fn send_wire_config<I: DatagramIo>(&self, session: &mut HostSession<I>, action: ConfigEmitAction) {
        match action {
            ConfigEmitAction::None => {}
            ConfigEmitAction::Full(c) => {
                let _ = session.send_control(ControlMessage::DisplayConfigChange {
                    w: c.width.min(u16::MAX as u32) as u16,
                    h: c.height.min(u16::MAX as u32) as u16,
                    fps: c.fps.min(u16::MAX as u32) as u16,
                });
                let _ = session.send_control(ControlMessage::StreamConfig {
                    codec: c.codec,
                    width: c.width.min(u16::MAX as u32) as u16,
                    height: c.height.min(u16::MAX as u32) as u16,
                    fps: c.fps.min(u16::MAX as u32) as u16,
                    bitrate_kbps: c.bitrate_kbps,
                });
            }
            ConfigEmitAction::RateOnly(c) => {
                let _ = session.send_control(ControlMessage::StreamConfig {
                    codec: c.codec,
                    width: c.width.min(u16::MAX as u32) as u16,
                    height: c.height.min(u16::MAX as u32) as u16,
                    fps: c.fps.min(u16::MAX as u32) as u16,
                    bitrate_kbps: c.bitrate_kbps,
                });
            }
        }
    }

    /// Sleep that keeps servicing GUI commands. Returns true on stop.
    fn idle(&mut self, dur: Duration) -> bool {
        let end = Instant::now() + dur;
        while Instant::now() < end {
            let (stop, _) = self.poll_commands();
            if stop {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn open_transport(&mut self) -> Result<(Transport, &'static str), String> {
        if let Some(l) = self.pending_adb.take() {
            return Ok((Transport::stream(l), "adb"));
        }
        let sticky = self.usb_lost_at.is_some() && self.args.mode == Mode::Auto;
        let want_usb = match self.args.mode {
            Mode::Usb | Mode::Adb => true,
            Mode::Lan => false,
            // Both never goes through here (multi::run_both); behaves like Auto if it ever did.
            Mode::Auto | Mode::Both => {
                sticky || (self.sh.usb_present.load(Ordering::Relaxed) && Instant::now() >= self.usb_backoff_until)
            }
        };
        if want_usb {
            match open_usb(&self.args, &self.usb_token, Some(&self.sh)) {
                Ok(t) => {
                    if let Some(t0) = self.usb_lost_at.take() {
                        info!("usb: nối lại sau {} ms", t0.elapsed().as_millis());
                    }
                    return Ok(t);
                }
                Err(e) if sticky => return Err(e),
                Err(e) if self.args.mode == Mode::Auto => {
                    warn!("{e}; falling back to LAN for a while");
                    self.usb_backoff_until = Instant::now() + Duration::from_secs(30);
                }
                Err(e) => return Err(e),
            }
        }
        if self.lan.is_none() {
            let mut host_id = [0u8; 16];
            host_id.copy_from_slice(&self.kp.public_bytes()[..16]);
            self.lan = Some(open_lan(self.args.bind, host_id, self.sh.clone())?);
        }
        let lan = self.lan.clone().ok_or_else(|| "LAN handle unavailable".to_string())?;
        Ok((Transport::lan(lan), "lan"))
    }
}

/// Clears link-active flags however `run_session` returns.
struct LinkGuard {
    sh: Arc<Shared>,
    lan_established: Option<Arc<AtomicBool>>,
}
impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.sh.usb_link_open.store(false, Ordering::Relaxed);
        self.sh.dev_refresh.store(true, Ordering::Relaxed);
        if let Some(est) = &self.lan_established {
            est.store(false, Ordering::SeqCst);
        }
    }
}

/// Writes a received Android log to the logs folder and notes it in the log.
fn save_android_log(done: &crate::logfile::FinishedLog) {
    if done.name == crate::bench::ANDROID_REPORT_NAME {
        // Benchmark results of the client: merged into the host report, not a log file.
        crate::bench::set_android_json(&done.data);
        info!("bench: nhận kết quả Android ({} byte)", done.data.len());
        return;
    }
    match crate::logfile::save_android_log(&crate::logfile::logs_dir(), &done.name, &done.data) {
        Ok(p) => info!(
            "đã nhận log Android \"{}\" ({} byte{}) -> {}",
            done.name,
            done.data.len(),
            if done.missing > 0 { format!(", thiếu {} đoạn", done.missing) } else { String::new() },
            p.display()
        ),
        Err(e) => warn!("không lưu được log Android \"{}\": {e}", done.name),
    }
}

fn waiting_message(link: &str) -> &'static str {
    match link {
        "usb" | "adb" => "Đang chờ thiết bị Android qua USB...",
        "lan" => "Đang chờ thiết bị kết nối qua mạng LAN...",
        _ => "Đang chờ thiết bị kết nối...",
    }
}

fn run_session(ctx: &mut Ctx, transport: Transport, link: &'static str) -> Result<End, String> {
    boost_thread_priority("session");
    let reliable = transport.reliable();
    let io_stats = transport.io.clone();
    let usb_stats = transport.usb_stats();
    let (lan_peer, lan_established) = match &transport.kind {
        TransportKind::Lan(h) => {
            // Forget the previous client and any stale datagrams.
            h.established.store(false, Ordering::SeqCst);
            *h.peer.lock().unwrap_or_else(|e| e.into_inner()) = None;
            while h.rx.lock().unwrap_or_else(|e| e.into_inner()).try_recv().is_ok() {}
            (Some(h.peer.clone()), Some(h.established.clone()))
        }
        _ => (None, None),
    };
    let session_otp = ctx.otp_for(link);
    let mut session =
        HostSession::new(transport, ctx.kp.clone(), &session_otp, rv_session::USB_HOST_ID).map_err(|e| e.to_string())?;
    session.set_codec(rv_proto::codec_flags::CODEC_H264);
    session.set_reliable(reliable);
    let mut fec = lanpace::FecCtl::new();
    if !reliable {
        session.set_loss_floor(fec.floor()); // Wi-Fi: parity from the first frame
    }
    ctx.sh.usb_link_open.store(link != "lan", Ordering::Relaxed);
    ctx.sh.reliable_link.store(reliable, Ordering::Relaxed);
    ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
    let _guard = LinkGuard { sh: ctx.sh.clone(), lan_established: lan_established.clone() };
    let session_opened_at = Instant::now();
    let mut adb_fallback_armed = false;
    let mut last_dbg = Instant::now();
    let mut last_session_err = String::new();
    let mut session_err_gate = WarnGate::new();
    ctx.set_status(State::Waiting, link, None, waiting_message(link));

    let (mut established, mut streaming, mut connecting) = (false, false, false);
    let mut last_tick = Instant::now();
    let mut last_stats_emit = Instant::now();
    let mut last_mic_vu_emit = Instant::now();
    let mic_link = crate::mic::source_arbiter::MicSourceLink::from_link_str(link);
    let mut last_bench_tick = Instant::now();
    let mut last_stats: Option<(f64, u64, f64)> = None;
    let stats_epoch = Instant::now();
    let mut frame_stats = crate::frame_stats::FrameStats::new();
    let mut last_rx_peer_key = rv_session::PEER_UNKNOWN;
    let mut locked_shown = false;
    let mut logs = LogAssembler::new();
    let mut input_gate = WarnGate::new();
    // Input injection runs on WinInjector's own clean thread (`rv-input`) which follows the input desktop.
    let input_system = crate::session_state::running_as_system();
    let mut last_input_reattach: Option<Instant> = None;
    let mut last_log_flush = Instant::now();
    let mut last_activity = Instant::now();
    let mut pending_video: Option<VideoOut> = None;
    // Always require a real IDR on initial join, resume, config change, RequestIdr, or send error.
    let mut need_key = true;
    let mut cfg_emitter = StreamConfigEmitter::new();
    let mut latest_config_epoch: u64 = ctx.active.map_or(0, |a| a.config_epoch);

    loop {
        let (stop, otp_changed) = ctx.poll_commands();
        if stop {
            ctx.mic.set_link_connected(mic_link, false);
            ctx.sh.set_ready(false);
            return Ok(End::Stop);
        }
        if otp_changed && !established && link != "usb" {
            // The PSK is bound at session creation: restart with the new OTP.
            return Ok(End::Reopen);
        }
        if ctx.args.mode == Mode::Auto
            && link == "lan"
            && !established
            && ctx.sh.usb_present.load(Ordering::Relaxed)
            && Instant::now() >= ctx.usb_backoff_until
        {
            info!("USB device appeared; switching from LAN to USB");
            return Ok(End::Reopen);
        }
        // If AOA opened on a silent interface (0 bytes received for >= 2 s), arm ADB reverse in the
        // background and promote an incoming ADB client immediately instead of holding a silent slot.
        if !established
            && link == "usb"
            && io_stats.dg_in.load(Ordering::Relaxed) == 0
            && session_opened_at.elapsed() >= Duration::from_secs(2)
        {
            if !adb_fallback_armed {
                adb_fallback_armed = true;
                std::thread::spawn(|| {
                    let _ = adb::ensure_listener();
                    if adb::device_present() {
                        let _ = adb::arm_reverse();
                    }
                });
            }
            if let Ok(Some(adb_link)) = adb::accept_pending() {
                info!("USB: AOA im lặng (0 B); chuyển ngay sang kết nối ADB reverse đang chờ");
                ctx.pending_adb = Some(adb_link);
                return Ok(End::Reopen);
            }
        }

        let mut got_rx = false;
        let max_rx_batch = if established { 64 } else { 1 };
        let idle_wait = if connecting { Duration::from_millis(2) } else { Duration::from_millis(25) };
        for _ in 0..max_rx_batch {
            let rx_res = if established {
                session.io_mut().try_recv()
            } else {
                session.io_mut().recv(idle_wait)
            };
            match rx_res {
                Ok(Some(dg)) => {
                    got_rx = true;
                    if let Some(p) = &lan_peer {
                        if let Some(addr) = *p.lock().unwrap_or_else(|e| e.into_inner()) {
                            last_rx_peer_key = rv_session::peer_key(&addr);
                        }
                    }
                    if !established && !connecting && dg.first() == Some(&rv_session::HS_MAGIC) {
                        connecting = true;
                        let peer = lan_peer
                            .as_ref()
                            .and_then(|p| p.lock().unwrap_or_else(|e| e.into_inner()).map(|a| a.to_string()));
                        ctx.set_status(State::Connecting, link, peer, "Đang bắt tay bảo mật với thiết bị...");
                    }
                    if let Err(e) = session.handle_datagram_from(last_rx_peer_key, &dg, Instant::now()) {
                        match e {
                            rv_session::SessionError::RateLimited => {
                                if session_err_gate.should_log("rate_limited") {
                                    warn!("handshake rate limited");
                                }
                            }
                            rv_session::SessionError::Locked(ms) => {
                                warn!("peer locked out after wrong OTP ({ms} ms left)");
                                if !established {
                                    let msg = format!("Sai mã OTP nhiều lần, thiết bị bị khóa tạm thời ({} giây)", ms / 1000 + 1);
                                    let (l, p) = (link, ctx.peer.clone());
                                    ctx.set_status(State::Waiting, l, p, &msg);
                                }
                            }
                            e => {
                                let msg = e.to_string();
                                last_session_err = msg.clone();
                                if session_err_gate.should_log(&msg) {
                                    warn!("session: {msg}");
                                }
                            }
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("link lost: {e}");
                    if link != "lan" && ctx.args.mode != Mode::Lan {
                        warn!("usb: mất kết nối (đổi vai trò sạc?) → chờ thiết bị…");
                        ctx.usb_lost_at = Some(Instant::now());
                        ctx.usb_backoff_until = Instant::now();
                    }
                    ctx.mic.set_link_connected(mic_link, false);
                    ctx.sh.set_ready(false);
                    return Ok(End::Reopen);
                }
            }
        }
        if last_tick.elapsed() >= Duration::from_millis(100) {
            session.tick(Instant::now());
            last_tick = Instant::now();
        }
        if last_dbg.elapsed() >= Duration::from_secs(2) {
            last_dbg = Instant::now();
            let stage = if streaming {
                "streaming"
            } else if established {
                "established (waiting for first video frame)"
            } else if connecting {
                "handshake in progress (client msg1 seen, not yet established)"
            } else if io_stats.dg_in.load(Ordering::Relaxed) == 0 {
                "idle (no datagram received from client yet)"
            } else {
                "handshake (datagrams seen, not established)"
            };
            let raw = usb_stats
                .as_ref()
                .map(|u| {
                    let loc = u.location();
                    format!(
                        " usb_ep_in=0x{:02x} usb_ep_out=0x{:02x} usb_dev={}-{} usb_first_in={:?} usb_raw_in={}B usb_raw_out={}B write_errors={} pipe_err={:?}",
                        loc.ep_in,
                        loc.ep_out,
                        loc.bus,
                        loc.address,
                        u.first_bytes().unwrap_or_default(),
                        u.raw_in_bytes.load(Ordering::Relaxed),
                        u.raw_out_bytes.load(Ordering::Relaxed),
                        u.write_errors.load(Ordering::Relaxed),
                        u.last_error().unwrap_or_default()
                    )
                })
                .unwrap_or_default();
            info!(
                "link-stats link={link} stage={stage} in={}dg/{}B out={}dg/{}B{raw} last_session_err={:?}",
                io_stats.dg_in.load(Ordering::Relaxed),
                io_stats.bytes_in.load(Ordering::Relaxed),
                io_stats.dg_out.load(Ordering::Relaxed),
                io_stats.bytes_out.load(Ordering::Relaxed),
                last_session_err,
            );
        }

        while let Some(ev) = session.poll_session_event() {
            match ev {
                HostSessionEvent::Established { client_static } => {
                    established = true;
                    connecting = false;
                    streaming = false;
                    need_key = true;
                    cfg_emitter.reset();
                    last_session_err.clear();
                    let _ = session_err_gate.recovered();
                    if let Some(est) = &lan_established {
                        est.store(true, Ordering::SeqCst);
                    }
                    let peer = lan_peer
                        .as_ref()
                        .and_then(|p| p.lock().unwrap_or_else(|e| e.into_inner()).map(|a| a.to_string()))
                        .unwrap_or_else(|| client_static[..6].iter().map(|b| format!("{b:02x}")).collect::<String>());
                    ctx.set_status(State::Connected, link, Some(peer), "Đã kết nối, đang chuẩn bị truyền hình ảnh");
                    if let Some(a) = ctx.active {
                        latest_config_epoch = latest_config_epoch.max(a.config_epoch);
                        let act = cfg_emitter.emit_structural(WireStreamConfig::from_active(a), Instant::now());
                        ctx.send_wire_config(&mut session, act);
                        if let TransportKind::Lan(h) = &session.io_mut().kind {
                            h.pace.set_stream_bitrate(a.bitrate_bps as u64);
                        }
                    }
                    ctx.sh.idr.store(true, Ordering::Relaxed);
                    ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
                    ctx.sh.set_ready(true);
                    ctx.mic.set_link_connected(mic_link, true);
                    let cfg = ctx.mic.mic_config_for(mic_link);
                    let _ = session.send_mic_config(&cfg);
                    let _ = ctx.mic.take_config_dirty();
                }
                HostSessionEvent::Disconnected => {
                    info!("client disconnected; waiting for a new connection");
                    established = false;
                    streaming = false;
                    connecting = false;
                    need_key = true;
                    cfg_emitter.reset();
                    if let Some(est) = &lan_established {
                        est.store(false, Ordering::SeqCst);
                    }
                    ctx.mic.set_link_connected(mic_link, false);
                    ctx.sh.set_ready(false);
                    let _ = ctx.sh.set_paused(false);
                    // The client may vanish with fingers down (cable pulled, app killed): lift every
                    // contact so Windows does not keep a touch "held" (apps freeze / misbehave).
                    if let Some(inj) = ctx.injector.as_mut() {
                        inj.release_all();
                    }
                    ctx.rtt_us = None;
                    ctx.decode_us = None;
                    ctx.sh.client_max_w.store(0, Ordering::Relaxed);
                    ctx.sh.client_max_h.store(0, Ordering::Relaxed);
                    ctx.sh.client_max_fps.store(0, Ordering::Relaxed);
                    ctx.set_status(State::Waiting, link, None, "Thiết bị đã ngắt kết nối, đang chờ kết nối lại...");
                    *ctx.sh.peer_name.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
                    if session_otp != ctx.otp_for(link) {
                        return Ok(End::Reopen);
                    }
                }
                HostSessionEvent::Input { event, .. } => {
                    if matches!(event, rv_proto::InputEvent::SecureAttention)
                        && control::json_mode()
                        && crate::session_state::running_as_system()
                    {
                        // Delegate Ctrl+Alt+Del to the Session-0 RemoteViewSvc parent so
                        // `sas.dll!SendSAS(FALSE)` runs in Session 0 per Microsoft's contract.
                        control::emit(&serde_json::json!({"event": "sas_req"}));
                    } else if ctx.sh.locked.load(Ordering::Relaxed) {
                        // Injection into the lock screen is refused by Windows; say so once, not per event.
                        if input_gate.should_log("locked") {
                            warn!("input: bỏ qua thao tác vì màn hình đang khóa");
                        }
                    } else if let Some(inj) = ctx.injector.as_mut() {
                        // The captured output's rect follows mode changes: map onto the live one.
                        if let Ok(r) = ctx.sh.cap_rect.lock() {
                            if r.width() > 0 && r.height() > 0 {
                                inj.set_display(*r);
                            }
                        }
                        // Keys/text must not be dropped for 2 s after a failed injection (a lost key-up leaves
                        // modifiers stuck): re-attach quickly for them; touch floods keep the 2 s limit.
                        let reattach_gap = if matches!(event, rv_proto::InputEvent::Key { .. } | rv_proto::InputEvent::Text(_)) {
                            Duration::from_millis(250)
                        } else {
                            Duration::from_secs(2)
                        };
                        let mut res = inj.inject(&event);
                        // Forced re-attach + device re-creation at most once per 2 s: a persistent
                        // error must not destroy/create synthetic devices on every event.
                        if res.is_err()
                            && input_system
                            && last_input_reattach.is_none_or(|t| t.elapsed() >= reattach_gap)
                        {
                            last_input_reattach = Some(Instant::now());
                            inj.on_desktop_changed();
                            res = inj.inject(&event);
                        }
                        match res {
                            Ok(()) => {
                                if let Some(n) = input_gate.recovered() {
                                    info!("input: hoạt động trở lại (đã ẩn {n} cảnh báo lặp lại)");
                                }
                            }
                            Err(e) => {
                                if input_gate.should_log(&e.to_string()) {
                                    warn!("input: {e}");
                                }
                            }
                        }
                    }
                }
                HostSessionEvent::Control(ControlMessage::RequestIdr) => {
                    crate::health::on_idr_request();
                    crate::health::on_idr_granted();
                    need_key = true;
                    ctx.sh.idr.store(true, Ordering::Relaxed);
                    ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
                }
                HostSessionEvent::Control(ControlMessage::PauseVideo(p)) => {
                    let _ = ctx.sh.set_paused(p);
                    if p {
                        // App went to the background: its touch stream stops without UP events.
                        if let Some(inj) = ctx.injector.as_mut() {
                            inj.release_all();
                        }
                    }
                    if !p {
                        need_key = true;
                        ctx.sh.idr.store(true, Ordering::Relaxed);
                        ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
                    }
                }
                HostSessionEvent::Control(ControlMessage::QualitySliderUpdate { quality, width, height, fps }) => {
                    let sh = &ctx.sh;
                    sh.quality.store(quality.clamp(1, 100) as u32, Ordering::Relaxed);
                    sh.bitrate_override_bps.store(0, Ordering::Relaxed);
                    if width > 0 && height > 0 {
                        sh.width.store(width as u32, Ordering::Relaxed);
                        sh.height.store(height as u32, Ordering::Relaxed);
                    }
                    if fps > 0 {
                        sh.fps.store((fps as u32).min(240), Ordering::Relaxed);
                    }
                    sh.bump();
                    info!("client slider: quality {quality}, {width}x{height}@{fps}");
                }
                HostSessionEvent::Control(ControlMessage::Hello { codecs, max_w, max_h, max_fps, .. }) => {
                    let hevc = codecs & rv_proto::codec_mask::H265 != 0;
                    let mut changed = ctx.sh.client_hevc.swap(hevc, Ordering::SeqCst) != hevc;
                    if ctx.sh.client_max_w.swap(max_w as u32, Ordering::Relaxed) != max_w as u32 {
                        changed = true;
                    }
                    if ctx.sh.client_max_h.swap(max_h as u32, Ordering::Relaxed) != max_h as u32 {
                        changed = true;
                    }
                    if ctx.sh.client_max_fps.swap(max_fps as u32, Ordering::Relaxed) != max_fps as u32 {
                        changed = true;
                    }
                    if changed {
                        ctx.sh.bump();
                    }
                    info!("client Hello: codecs mask {codecs:#x} (hevc={hevc}), max {max_w}x{max_h}@{max_fps}");
                    adopt_client_mode(&ctx.sh, max_w as u32, max_h as u32);
                }
                HostSessionEvent::Control(ControlMessage::DeviceInfo { name }) => {
                    info!("client DeviceInfo: {name:?}");
                    *ctx.sh.peer_name.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.clone());
                    ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
                    let (st, msg) = (ctx.state, ctx.message.clone());
                    ctx.set_status(st, link, Some(name), &msg);
                }
                HostSessionEvent::Control(ControlMessage::FeedbackStats { rtt_us, decode_us, loss_permille, .. }) => {
                    ctx.rtt_us = Some(rtt_us);
                    ctx.decode_us = (decode_us > 0).then_some(decode_us);
                    if !reliable {
                        fec.on_feedback(loss_permille);
                        session.set_loss_floor(fec.floor());
                    }
                }
                HostSessionEvent::Control(ControlMessage::LogChunk { name, seq, last, data }) => {
                    if let Some(done) = logs.push(&name, seq, last, &data, Instant::now()) {
                        save_android_log(&done);
                    }
                }
                HostSessionEvent::Control(ControlMessage::ShowWindowsKeyboard { show }) => {
                    std::thread::spawn(move || crate::textfocus::set_windows_keyboard(show));
                }
                HostSessionEvent::MicAudio(pkt) => {
                    ctx.mic.push_audio(mic_link, pkt);
                }
                HostSessionEvent::MicState(st) => {
                    ctx.mic.on_client_state(mic_link, st);
                    ctx.emit_status_quiet();
                }
                HostSessionEvent::Control(_) => {}
            }
        }

        // Lock-screen transitions: tell the user (GUI status) what to do.
        let locked = ctx.sh.locked.load(Ordering::Relaxed);
        if locked != locked_shown && established {
            locked_shown = locked;
            let (st, l, p) = (ctx.state, link, ctx.peer.clone());
            if locked {
                ctx.set_status(st, l, p, crate::session_state::LOCKED_MESSAGE);
            } else {
                ctx.set_status(st, l, p, if streaming { "Đang truyền màn hình" } else { "Đã kết nối, đang chuẩn bị truyền hình ảnh" });
            }
        }
        if last_log_flush.elapsed() >= Duration::from_secs(1) {
            last_log_flush = Instant::now();
            for done in logs.flush_stale(Instant::now(), Duration::from_secs(3)) {
                save_android_log(&done);
            }
        }

        // Video-thread notifications.
        loop {
            match ctx.evrx.try_recv() {
                Ok(VideoEvent::Active(a)) => {
                    latest_config_epoch = latest_config_epoch.max(a.config_epoch);
                    ctx.active = Some(a);
                    if let TransportKind::Lan(h) = &session.io_mut().kind {
                        h.pace.set_stream_bitrate(a.bitrate_bps as u64);
                    }
                    if established {
                        let wcfg = WireStreamConfig::from_active(a);
                        if cfg_emitter.needs_structural(wcfg) {
                            need_key = true;
                            if !cfg_emitter.has_sent() {
                                let act = cfg_emitter.emit_structural(wcfg, Instant::now());
                                ctx.send_wire_config(&mut session, act);
                            }
                        }
                    }
                }
                Ok(VideoEvent::RateUpdate { fps, bitrate_bps }) => {
                    if let Some(a) = ctx.active.as_mut() {
                        a.fps = fps;
                        a.bitrate_bps = bitrate_bps;
                    }
                    if let TransportKind::Lan(h) = &session.io_mut().kind {
                        h.pace.set_stream_bitrate(bitrate_bps as u64);
                    }
                    if established {
                        cfg_emitter.note_rate(fps, bitrate_bps / 1000, Instant::now());
                    }
                }
                Ok(VideoEvent::Bitrate(bps)) => {
                    if let Some(a) = ctx.active.as_mut() {
                        a.bitrate_bps = bps;
                        if let TransportKind::Lan(h) = &session.io_mut().kind {
                            h.pace.set_stream_bitrate(bps as u64);
                        }
                        if established {
                            cfg_emitter.note_rate(a.fps, bps / 1000, Instant::now());
                        }
                    }
                }
                Ok(VideoEvent::Stats { fps, kbps, encode_ms }) => {
                    ctx.last_video_kbps = kbps;
                    last_stats = Some((fps, kbps, encode_ms));
                }
                Ok(VideoEvent::Fatal(m)) => return Err(m),
                Err(_) => break,
            }
        }
        if let Some(c) = ctx.sh.codec_flag.load(Ordering::SeqCst).try_into().ok().filter(|c: &u8| *c != 0) {
            session.set_codec(c);
        }

        if !established {
            // Drop anything queued while nobody was listening.
            pending_video = None;
            while ctx.vrx.try_recv().is_ok() {}
            while ctx.arx.try_recv().is_ok() {}
            while ctx.curx.try_recv().is_ok() {}
            continue;
        }
        let rate_act = cfg_emitter.poll_rate(Instant::now());
        ctx.send_wire_config(&mut session, rate_act);

        if ctx.sh.log_request.swap(false, Ordering::SeqCst) {
            let _ = session.send_control(ControlMessage::RequestLog);
            info!("đã gửi yêu cầu lấy log từ thiết bị Android");
        }
        if ctx.mic.take_config_dirty() {
            let cfg = ctx.mic.mic_config_for(mic_link);
            let _ = session.send_mic_config(&cfg);
        }
        if let Some((src, telem)) = ctx.mic.take_telemetry() {
            if src == mic_link {
                let _ = session.send_mic_telemetry(&telem);
            }
        }
        if last_mic_vu_emit.elapsed() >= Duration::from_millis(250) {
            last_mic_vu_emit = Instant::now();
            if ctx.mic.status_snapshot().active_source != "none" {
                ctx.emit_status_quiet();
            }
        }
        bench_drain_outbox(|m| session.send_control(m).is_ok());
        if crate::bench::active() && last_bench_tick.elapsed() >= Duration::from_secs(1) {
            last_bench_tick = Instant::now();
            crate::bench::link_tick(bench_link_tick(
                link,
                &io_stats,
                usb_stats.as_ref(),
                ctx.rtt_us,
                ctx.decode_us,
                0,
                if reliable { 0.0 } else { fec.floor() },
                ctx.sh.lan_rate_pct.load(Ordering::Relaxed),
            ));
        }
        let mut did_work = got_rx;
        while let Ok(u) = ctx.curx.try_recv() {
            did_work = true;
            let msg = match u {
                CursorUpdate::Shape { w, h, hot_x, hot_y, rgba } => ControlMessage::CursorShape { w, h, hot_x, hot_y, rgba },
                CursorUpdate::Pos { x, y, visible } => ControlMessage::CursorPos { x, y, visible },
                CursorUpdate::TextFocus { active, x, y, w, h, password } => {
                    ControlMessage::TextInputFocus { active, x, y, w, h, password }
                }
                CursorUpdate::ExternalKeyboard { present } => ControlMessage::ExternalKeyboard { present },
            };
            let _ = session.send_control(msg);
        }
        if reliable {
            session.set_loss(0.0); // ordered, lossless pipe: FEC parity is wasted bytes
        }
        loop {
            let next = if let Some(v) = pending_video.take() {
                Ok(v)
            } else {
                ctx.vrx.try_recv()
            };
            match next {
                Ok(v) => {
                    did_work = true;
                    let t_send = Instant::now();
                    let chan_ms = t_send.saturating_duration_since(v.enq).as_secs_f64() * 1000.0;
                    // Drop frames from any superseded config epoch so stale frames never follow a new VideoConfig.
                    if v.config_epoch < latest_config_epoch {
                        crate::health::on_delta_discarded();
                        crate::bench::on_frame_sent(false, chan_ms, 0.0);
                        continue;
                    }
                    latest_config_epoch = latest_config_epoch.max(v.config_epoch);
                    let wcfg = WireStreamConfig::from_video_out(&v);
                    let needs_cfg = cfg_emitter.needs_structural(wcfg);
                    if (needs_cfg || need_key) && !v.key {
                        if needs_cfg {
                            need_key = true;
                            ctx.sh.idr.store(true, Ordering::Relaxed);
                        }
                        crate::health::on_delta_discarded();
                        crate::bench::on_frame_sent(false, chan_ms, 0.0);
                        continue;
                    }
                    if needs_cfg {
                        let act = cfg_emitter.emit_structural(wcfg, Instant::now());
                        ctx.send_wire_config(&mut session, act);
                    }
                    session.set_codec(v.codec_flag);
                    if !reliable && v.key {
                        session.set_loss_floor(fec.keyframe_floor());
                    }
                    let send_res = session.send_video_frame(v.frame_id, v.ts_us, &v.data, v.key);
                    if !reliable && v.key {
                        session.set_loss_floor(fec.floor());
                    }
                    if let Err(e) = send_res {
                        warn!("video send ({} B, key={}): {e}", v.data.len(), v.key);
                        crate::health::on_send_failed();
                        need_key = true;
                        crate::bench::on_frame_sent(false, chan_ms, 0.0);
                        ctx.sh.idr.store(true, Ordering::Relaxed);
                    } else {
                        if v.key {
                            need_key = false;
                        }
                        crate::bench::on_frame_sent(true, chan_ms, t_send.elapsed().as_secs_f64() * 1000.0);
                        frame_stats.record(stats_epoch.elapsed().as_secs_f64());
                        if !streaming {
                            streaming = true;
                            let peer = ctx.peer.clone();
                            let msg = if ctx.sh.locked.load(Ordering::Relaxed) {
                                crate::session_state::LOCKED_MESSAGE
                            } else {
                                "Đang truyền màn hình"
                            };
                            ctx.set_status(State::Streaming, link, peer, msg);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err("video thread stopped".into()),
            }
        }
        while let Ok(au) = ctx.arx.try_recv() {
            did_work = true;
            let _ = session.send_audio(au.seq, au.ts_us, FRAME_MS, CHANNELS_RATE, au.payload);
        }

        if streaming && last_stats_emit.elapsed() >= Duration::from_secs(1) {
            last_stats_emit = Instant::now();
            if let (Some((fps, kbps, encode_ms)), Some(a)) = (last_stats, ctx.active) {
                if control::json_mode() {
                    control::emit(&control::stats_json(&Stats {
                        fps,
                        bitrate_kbps: kbps,
                        encode_ms,
                        rtt_ms: ctx.rtt_us.map(|r| r as f64 / 1000.0),
                        decode_ms: ctx.decode_us.map(|u| u as f64 / 1000.0),
                        encoder: a.kind.name().to_string(),
                        width: a.width,
                        height: a.height,
                        frame: frame_stats.summary(stats_epoch.elapsed().as_secs_f64()),
                    }));
                }
            }
        }

        // Wait for the next encoded video frame (wakes immediately on send):
        // 1 ms when active for minimal input latency, backing off to 4 ms when the desktop
        // has been static for > 50 ms so idle CPU wakeups drop 4x.
        if did_work {
            last_activity = Instant::now();
        } else {
            let wait = if last_activity.elapsed() < Duration::from_millis(50) {
                Duration::from_millis(1)
            } else {
                Duration::from_millis(4)
            };
            match ctx.vrx.recv_timeout(wait) {
                Ok(v) => pending_video = Some(v),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("video thread stopped".into()),
            }
        }
    }
}

fn run(argv: Vec<String>) -> Result<(), String> {
    let a = match parse_args(argv) {
        Ok(a) => a,
        Err(m) => {
            if !m.is_empty() {
                eprintln!("error: {m}");
            }
            eprintln!("{USAGE}");
            return Err(String::new());
        }
    };
    control::set_json_mode(a.json);
    for ig in &a.ignored {
        warn!("bỏ qua tham số không biết: {ig} (khác phiên bản giữa GUI/dịch vụ/host?)");
    }
    // Effective settings of THIS worker (the service logs the same line with its `source=`), so a
    // boot-started and a GUI-started worker can be compared at a glance in the log.
    info!(
        "settings: fps={} idle_fps={} quality={} mode={} display={} codec={:?} encoder={:?} size={}x{} audio_volume={} audio_muted={} game_priority={} source=worker-args",
        a.fps,
        a.idle_fps,
        a.quality,
        match a.mode { Mode::Auto => "auto", Mode::Usb => "usb", Mode::Adb => "adb", Mode::Lan => "lan", Mode::Both => "both" },
        if a.virtual_primary { "virtual" } else if a.mirror { "mirror" } else { "extend" },
        a.codec,
        a.encoder,
        a.width,
        a.height,
        a.audio_volume,
        a.audio_muted,
        a.game_priority
    );
    crate::winperf::set_game_priority(a.game_priority);
    let dpi_line = crate::session_state::set_dpi_aware();
    if crate::session_state::running_as_system() {
        let desk = crate::session_state::follow_input_desktop().unwrap_or_else(|| "?".into());
        info!("service: chạy dưới LocalSystem (desktop={desk}) — theo dõi được desktop khóa/Winlogon (ghi hình + điều khiển khi khóa máy)");
    }
    if !a.json && !a.list {
        // Under the GUI the GUI owns the log file (it receives these lines as JSON events).
        if let Some(p) = crate::logfile::init("remoteview-host") {
            info!("log file: {}", p.display());
        }
    }
    let otp = a.otp.clone().unwrap_or_else(control::random_otp);
    let (cmdtx, cmdrx) = mpsc::channel::<Command>();
    let sh = Arc::new(Shared {
        ready: AtomicBool::new(false),
        idr: AtomicBool::new(true),
        paused: AtomicBool::new(false),
        cursor_reset: AtomicBool::new(true),
        log_request: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        usb_present: AtomicBool::new(false),
        quality: AtomicU32::new(a.quality as u32),
        fps: AtomicU32::new(a.fps),
        idle_fps: AtomicU32::new(a.idle_fps),
        audio_volume: AtomicU32::new(a.audio_volume),
        audio_muted: AtomicBool::new(a.audio_muted),
        width: AtomicU32::new(a.width),
        height: AtomicU32::new(a.height),
        bitrate_override_bps: AtomicU32::new(a.bitrate_mbps.map_or(0, |m| m * 1_000_000)),
        cfg_gen: AtomicU32::new(0),
        codec_flag: AtomicU32::new(0),
        client_hevc: AtomicBool::new(true),
        client_max_w: AtomicU32::new(0),
        client_max_h: AtomicU32::new(0),
        client_max_fps: AtomicU32::new(0),
        usb_link_open: AtomicBool::new(false),
        reliable_link: AtomicBool::new(true),
        peer_name: Mutex::new(None),
        dev_refresh: AtomicBool::new(false),
        locked: AtomicBool::new(false),
        usb_slot_free: AtomicBool::new(true),
        usb_aoa_silent: AtomicBool::new(false),
        usb_kick: AtomicBool::new(false),
        usb_lost_ms: AtomicU64::new(0),
        usb_aoa_driver_broken: AtomicBool::new(false),
        usb_aoa_access_fails: AtomicU32::new(0),
        lan_peer_name: Mutex::new(None),
        lan_open: AtomicBool::new(a.otp.is_none()),
        lan_error: Mutex::new(None),
        lan_rate_pct: AtomicU32::new(100),
        cap_rect: Mutex::new(crate::Rect::default()),
        preferred_output: Mutex::new(None),
        wake_lock: Mutex::new(()),
        wake_cv: Condvar::new(),
    });
    let link0 = match a.mode {
        Mode::Usb => "usb",
        Mode::Adb => "adb",
        Mode::Lan => "lan",
        Mode::Auto | Mode::Both => "none",
    };
    if a.json {
        control::emit(&control::status_json(State::Starting, link0, None, &otp, "Đang khởi động host..."));
    }

    for line in crate::sysinfo::startup_report("rv-host") {
        info!("{line}");
    }
    if !dpi_line.is_empty() {
        info!("{dpi_line}");
    }
    let outputs = list_outputs().map_err(|e| e.to_string())?;
    if a.list {
        for o in &outputs {
            println!("adapter {} output {}: {}", o.adapter_index, o.output_index, o.describe());
        }
        let c = aoa::list_candidates(a.scan_all).unwrap_or_default();
        println!("usb android candidates: {c:?}; adb device: {}", adb::device_present());
        return Ok(());
    }

    // Pick the display to capture.
    // A RemoteView-owned SudoVDA monitor is used when asked for (extend / virtual) or when the
    // laptop has no active display at all (broken panel, no TeamViewer/spacedesk monitor):
    // mirroring "nothing" would only ever give a black picture.
    let any_attached = outputs.iter().any(|o| o.attached);
    let want_vdd = !a.mirror || a.virtual_primary || !any_attached;
    let make_primary = a.virtual_primary || !any_attached;
    let mut vdd_guard: Option<Arc<Mutex<crate::sudovda::SudoVdaMonitor>>> = None;
    let mut vdd_output = None;
    if want_vdd {
        // At early Windows boot (Winlogon), UMDF/IddCx SudoVDA may take a few seconds to finish
        // initializing; retry briefly before giving up.
        let attempts = if crate::session_state::running_as_system() { 10 } else { 2 };
        let mut last_err = String::new();
        for attempt in 1..=attempts {
            if crate::session_state::running_as_system() {
                let _ = crate::session_state::follow_input_desktop();
            }
            match create_vdd(a.display_mode, make_primary) {
                Ok((guard, out)) => {
                    vdd_guard = Some(Arc::new(Mutex::new(guard)));
                    vdd_output = Some(out);
                    VDD_ACTIVE.store(true, Ordering::Relaxed);
                    break;
                }
                Err(e) => {
                    last_err = e;
                    if attempt < attempts {
                        warn!("vdisplay: lần thử {attempt}/{attempts} thất bại ({last_err}); thử lại sau 1.5s");
                        std::thread::sleep(Duration::from_millis(1500));
                    }
                }
            }
        }
        if vdd_output.is_none() && !last_err.is_empty() {
            warn!("vdisplay: {last_err}");
            if a.json {
                control::emit(&control::log_json(control::Level::Warn, &format!("Màn hình ảo: {last_err}")));
            }
        }
    }
    let outputs = if vdd_output.is_some() { list_outputs().map_err(|e| e.to_string())? } else { outputs };
    let prefer_virtual = vdd_output.is_some() || a.virtual_primary;
    let monitor = if let Some(m) = vdd_output {
        m
    } else if a.mirror {
        // The chosen output, else the laptop's own panel (never "first enumerated": virtual
        // drivers such as spacedesk can sort first and have a different aspect ratio).
        if let Some(m) = a.monitor.as_deref() {
            if !outputs.iter().any(|o| o.attached && o.name.eq_ignore_ascii_case(m)) {
                warn!("monitor {m} không còn kết nối; chọn tự động");
            }
        }
        pick_output(&outputs, a.monitor.as_deref()).cloned().ok_or("no attached output")?
    } else {
        ExistingOutput { index: a.output }.create(a.display_mode).map_err(|e| e.to_string())?.output
    };
    info!("capturing {} {:?} on '{}'", monitor.name, monitor.desktop_rect, monitor.adapter_name);
    info!("capture target: {}", monitor.describe());
    if let Ok(mut g) = sh.cap_rect.lock() {
        *g = monitor.desktop_rect;
    }

    // Probe capture + input early so we fail before waiting on a cable.
    // A failing probe is not fatal: the video thread re-enumerates, backs off and falls back to GDI.
    let (w, h) = match DesktopDuplicator::open(Some(&monitor.name)) {
        Ok(p) => p.size(),
        Err(e) => {
            warn!("capture: DXGI probe failed ({e}); the video thread will retry and fall back to GDI");
            (monitor.desktop_rect.width().max(0) as u32, monitor.desktop_rect.height().max(0) as u32)
        }
    };
    let injector = match WinInjector::new(monitor.desktop_rect) {
        Ok(i) => Some(i),
        Err(e) => {
            warn!("input: disabled ({e})");
            None
        }
    };

    let kp = Keypair::generate().map_err(|e| e.to_string())?;
    info!("host key fingerprint: {}", kp.fingerprint());
    if !a.json {
        println!("OTP: {otp}");
    }

    let start = Instant::now();
    let (vtx, vrx) = mpsc::sync_channel::<VideoOut>(4);
    let (atx, arx) = mpsc::sync_channel::<AudioOut>(64);
    let (evtx, evrx) = mpsc::channel::<VideoEvent>();
    let (curtx, curx) = mpsc::channel::<CursorUpdate>();
    {
        let sh = sh.clone();
        let (out_name, out_rect) = (monitor.name.clone(), monitor.desktop_rect);
        let prefs = VideoPrefs { codec: a.codec, encoder: a.encoder, prefer_virtual };
        std::thread::spawn(move || video_thread(out_name, out_rect, prefs, start, sh, vtx, evtx));
    }
    {
        let sh = sh.clone();
        let dev = a.audio_device.clone();
        std::thread::spawn(move || audio_thread(dev, start, sh, atx));
    }
    {
        let sh = sh.clone();
        let vdd_mon = vdd_guard.clone();
        std::thread::spawn(move || session_monitor_thread(sh, vdd_mon, make_primary));
    }
    {
        let sh = sh.clone();
        std::thread::spawn(move || cursor_thread(sh, curtx));
    }
    {
        let (sh, scan) = (sh.clone(), a.scan_all);
        std::thread::spawn(move || devices_thread(scan, sh));
    }
    if a.json {
        let sh = sh.clone();
        std::thread::spawn(move || stdin_thread(cmdtx, sh));
    } else {
        drop(cmdtx);
    }

    let _playback_guard = match crate::mic::device_guard::DefaultPlaybackGuard::new() {
        Ok(g) => Some(g),
        Err(e) => {
            warn!("mic-guard: DefaultPlaybackGuard unavailable ({e})");
            None
        }
    };
    let mic = Arc::new(crate::mic::MicRuntime::start(Arc::new(AtomicBool::new(false))));
    let mut ctx = Ctx {
        args: a,
        sh,
        kp,
        otp,
        usb_token: control::persistent_token(),
        lan: None,
        pending_adb: None,
        injector,
        vrx,
        arx,
        evrx,
        cmdrx,
        curx,
        active: None,
        rtt_us: None,
        decode_us: None,
        last_video_kbps: 0,
        state: State::Starting,
        link: link0,
        peer: None,
        message: String::new(),
        usb_backoff_until: Instant::now(),
        usb_lost_at: None,
        clients_json: Vec::new(),
        mic,
    };
    info!("capture size {w}x{h}");

    // `--both`: USB and Wi-Fi/LAN at the same time (fan-out), own loop in multi.rs.
    if ctx.args.mode == Mode::Both {
        return multi::run_both(&mut ctx);
    }

    // Reconnect loop: never exits on a client disconnect, only on stop/fatal.
    loop {
        ctx.set_status(State::Waiting, link0, None, waiting_message(link0));
        let (transport, link) = match ctx.open_transport() {
            Ok(t) => t,
            Err(e) => {
                let lost = ctx.usb_lost_at.is_some() && ctx.args.mode != Mode::Lan;
                if !lost {
                    warn!("link: {e}; retrying");
                }
                // After a USB loss poll fast (200 ms) and forever; never treat it as a stop.
                if ctx.idle(Duration::from_millis(if lost { 200 } else { 1500 })) {
                    return Ok(());
                }
                continue;
            }
        };
        match run_session(&mut ctx, transport, link)? {
            End::Stop => return Ok(()),
            End::Reopen => {
                if ctx.pending_adb.is_some() {
                    continue; // queued ADB fallback is already accepted; promote immediately
                }
                let ms = if ctx.usb_lost_at.is_some() { 100 } else { 300 };
                if ctx.idle(Duration::from_millis(ms)) {
                    return Ok(());
                }
            }
        }
    }
}

/// Runs the host with CLI-style arguments (without the program name). Returns
/// the process exit code; with `--json-status` it speaks the JSON contract of
/// `CONTROL_PROTOCOL.md` on stdout/stdin.
pub fn run_cli(argv: Vec<String>) -> i32 {
    let res = run(argv);
    crate::bench::shutdown(); // never leave benchmark overrides / recording behind
    match res {
        Ok(()) => 0,
        Err(m) => {
            if !m.is_empty() {
                error!("{m}");
                if control::json_mode() {
                    control::emit(&control::status_json(State::Error, "none", None, "", &m));
                }
            }
            1
        }
    }
}

/// Creates RemoteView's own SudoVDA monitor and returns it with its DXGI output.
#[cfg(windows)]
fn create_vdd(mode: DisplayMode, primary: bool) -> std::result::Result<(crate::sudovda::SudoVdaMonitor, crate::capture::OutputInfo), String> {
    let m = crate::sudovda::SudoVdaMonitor::create(mode)?;
    if primary {
        if let Err(e) = crate::sudovda::make_primary(&m.gdi_name) {
            warn!("vdisplay: không đặt được làm màn hình chính: {e}");
        }
    }
    // DXGI sees the new output a moment after the display config does.
    for _ in 0..25 {
        if let Ok(outs) = list_outputs() {
            if let Some(o) = outs.into_iter().find(|o| o.attached && o.name.eq_ignore_ascii_case(&m.gdi_name)) {
                info!("vdisplay: RemoteView virtual display {} {:?}", o.name, o.desktop_rect);
                return Ok((m, o));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err(format!("màn hình ảo {} không xuất hiện trong DXGI", m.gdi_name))
}

#[cfg(not(windows))]
fn create_vdd(_mode: DisplayMode, _primary: bool) -> std::result::Result<(crate::sudovda::SudoVdaMonitor, crate::capture::OutputInfo), String> {
    Err("virtual display needs Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_fps_adapter_rises_fast_and_falls_slowly() {
        let t0 = Instant::now();
        let mut a = RcFpsAdapter::new_enabled(120, t0);
        // 60 fps content: first 0.5 s window is low (no change yet), second one lowers it.
        let mut now = t0;
        let mut changes = Vec::new();
        for _ in 0..180 {
            now += Duration::from_micros(16_667);
            if let Some(f) = a.on_frame(now, 120) {
                changes.push((now.duration_since(t0).as_millis(), f));
            }
        }
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].1, 60);
        assert!(changes[0].0 >= 1000, "falling needs two windows: {changes:?}");
        // Content speeds up to 120 fps: followed within ~100-150 ms, not after seconds.
        let rise_from = now;
        let mut rose = None;
        for _ in 0..120 {
            now += Duration::from_micros(8_333);
            // May first step to an intermediate value while the old window drains.
            if let Some(f) = a.on_frame(now, 120).filter(|f| *f == 120) {
                rose = Some((now.duration_since(rise_from).as_millis(), f));
                break;
            }
        }
        let (ms, f) = rose.expect("rises");
        assert_eq!(f, 120);
        assert!(ms <= 400, "rose after {ms} ms");
        // Unsupported: no further changes proposed.
        a.unsupported = true;
        assert_eq!(a.on_frame(now + Duration::from_secs(5), 120), None);
    }

    #[test]
    fn game_priority_flag_parses() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse_args(v(&["--usb"])).unwrap().game_priority);
        assert!(!parse_args(v(&["--game-priority", "off"])).unwrap().game_priority);
        assert!(parse_args(v(&["--game-priority", "on"])).unwrap().game_priority);
        assert!(parse_args(v(&["--game-priority", "maybe"])).is_err());
    }

    #[test]
    fn unknown_flags_are_ignored_with_their_value() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = parse_args(v(&["--usb", "--future-flag", "7", "--fps", "30", "--other"])).unwrap();
        assert_eq!(a.fps, 30);
        assert!(a.mode == Mode::Usb);
        assert_eq!(a.ignored, vec!["--future-flag 7".to_string(), "--other".to_string()]);
    }

    #[test]
    fn usb_plus_lan_selects_both_transports() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse_args(v(&["--both"])).unwrap().mode == Mode::Both);
        assert!(parse_args(v(&["--usb", "--lan"])).unwrap().mode == Mode::Both);
        assert!(parse_args(v(&["--lan", "--usb"])).unwrap().mode == Mode::Both);
        assert!(parse_args(v(&["--usb"])).unwrap().mode == Mode::Usb);
        assert!(parse_args(v(&["--lan"])).unwrap().mode == Mode::Lan);
    }

    #[test]
    fn fit_keeps_the_capture_aspect_and_never_enlarges() {
        // no limit / limit larger than the capture: the capture size as is
        assert_eq!(fit_size(2880, 1800, 0, 0), (2880, 1800));
        assert_eq!(fit_size(1920, 1080, 2800, 1752), (1920, 1080));
        // 16:10 panel into a 16:9 request: scaled by the tighter side, not stretched
        assert_eq!(fit_size(2880, 1800, 1920, 1080), (1728, 1080));
        // tablet 2800x1752 vs panel 2880x1800: 16:10 stays ~16:10 (snaps cleanly to 2800x1752)
        let (w, h) = fit_size(2880, 1800, 2800, 1752);
        assert!(w <= 2800 && h <= 1752);
        assert!(((w as f64 / h as f64) - 1.6).abs() < 0.002);
        // 2800x1752 (~1.598) into 2560x1600 (1.600) snaps to 2560x1600 instead of odd 2556x1600
        assert_eq!(fit_size(2800, 1752, 2560, 1600), (2560, 1600));
        // only one side limited
        assert_eq!(fit_size(2000, 1000, 1000, 5000), (1000, 500));
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        assert_eq!(truncate_utf8("DESKTOP-PC", 64), "DESKTOP-PC");
        // 'á' is 2 bytes in UTF-8 (bytes 1..3); truncating at 2 must not split it.
        assert_eq!(truncate_utf8("Máy tính", 2), "M");
        assert_eq!(truncate_utf8("Máy tính", 4), "Máy");
        assert_eq!(truncate_utf8("abcdef", 3), "abc");
    }

    #[test]
    fn lan_ignores_discovery_magic_and_guards_established_peer() {
        let sh = Arc::new(Shared {
            ready: AtomicBool::new(false),
            idr: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            cursor_reset: AtomicBool::new(false),
            log_request: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            usb_present: AtomicBool::new(false),
            quality: AtomicU32::new(80),
            fps: AtomicU32::new(60),
            idle_fps: AtomicU32::new(0),
            audio_volume: AtomicU32::new(100),
            audio_muted: AtomicBool::new(false),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            bitrate_override_bps: AtomicU32::new(0),
            cfg_gen: AtomicU32::new(0),
            codec_flag: AtomicU32::new(0),
            client_hevc: AtomicBool::new(true),
            client_max_w: AtomicU32::new(0),
            client_max_h: AtomicU32::new(0),
            client_max_fps: AtomicU32::new(0),
            usb_link_open: AtomicBool::new(false),
            reliable_link: AtomicBool::new(true),
            peer_name: Mutex::new(None),
            dev_refresh: AtomicBool::new(false),
            locked: AtomicBool::new(false),
            usb_slot_free: AtomicBool::new(true),
            usb_aoa_silent: AtomicBool::new(false),
            usb_kick: AtomicBool::new(false),
            usb_lost_ms: AtomicU64::new(0),
            usb_aoa_driver_broken: AtomicBool::new(false),
            usb_aoa_access_fails: AtomicU32::new(0),
            lan_peer_name: Mutex::new(None),
            lan_open: AtomicBool::new(true),
            lan_error: Mutex::new(None),
            lan_rate_pct: AtomicU32::new(100),
            cap_rect: Mutex::new(crate::Rect::default()),
            preferred_output: Mutex::new(None),
            wake_lock: Mutex::new(()),
            wake_cv: Condvar::new(),
        });
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let bind_addr = probe.local_addr().unwrap();
        drop(probe);

        let lan = open_lan(bind_addr, [7u8; 16], sh.clone()).unwrap();
        let client_a = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_b = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr_a = client_a.local_addr().unwrap();

        // 1. Discovery beacon (RVD1...) must be ignored and must not set SharedPeer.
        let beacon = rv_transport::discovery::Announce {
            host_id: [1u8; 16],
            name: "other".into(),
            port: 47800,
            ..Default::default()
        }
        .encode()
        .unwrap();
        client_b.send_to(&beacon, bind_addr).unwrap();
        assert!(lan.rx.lock().unwrap().recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(*lan.peer.lock().unwrap(), None);

        // 1b. Non-handshake packet before established must be dropped and not lock SharedPeer.
        client_b.send_to(b"stray-pre-hs", bind_addr).unwrap();
        assert!(lan.rx.lock().unwrap().recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(*lan.peer.lock().unwrap(), None);

        // 2. Valid msg1 packet from client A sets SharedPeer and is delivered.
        let msg1_a = [0xA5, 1, 0, 0, 0, 1, b'h', b'i'];
        client_a.send_to(&msg1_a, bind_addr).unwrap();
        let pkt = lan.rx.lock().unwrap().recv_timeout(Duration::from_millis(200)).unwrap();
        assert_eq!(pkt, msg1_a);
        assert_eq!(*lan.peer.lock().unwrap(), Some(addr_a));

        // 3. Once established, stray packet from client B must NOT overwrite SharedPeer or be delivered.
        lan.established.store(true, Ordering::SeqCst);
        client_b.send_to(b"stray-b", bind_addr).unwrap();
        assert!(lan.rx.lock().unwrap().recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(*lan.peer.lock().unwrap(), Some(addr_a));

        // 4. Packet from established client A still gets through.
        client_a.send_to(b"data-a", bind_addr).unwrap();
        let pkt2 = lan.rx.lock().unwrap().recv_timeout(Duration::from_millis(200)).unwrap();
        assert_eq!(pkt2, b"data-a");

        sh.stop.store(true, Ordering::SeqCst);
    }
    #[test]
    fn lan_peer_decision_handles_retry_and_stray_packets() {
        let p1: SocketAddr = "10.0.0.2:50001".parse().unwrap();
        let p2: SocketAddr = "10.0.0.2:50002".parse().unwrap();
        let msg1 = [0xA5, 1, 0, 0, 0, 1, 9, 9];
        let msg3 = [0xA5, 3, 0, 0, 0, 1, 9, 9];
        let stray = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06];

        let mut active = None;
        // Stray non-msg1 must NOT lock active_peer.
        assert_eq!(decide_lan_peer(&mut active, false, p1, &stray), LanPeerDecision::DropUnestablishedNonMsg1);
        assert_eq!(active, None);

        // Valid msg1 from p1 sets active_peer.
        assert_eq!(decide_lan_peer(&mut active, false, p1, &msg1), LanPeerDecision::AcceptNewPeer);
        assert_eq!(active, Some(p1));
        assert_eq!(decide_lan_peer(&mut active, false, p1, &msg3), LanPeerDecision::Accept);

        // Client retries with new ephemeral port p2 while !established: msg1 replaces stale peer.
        assert_eq!(decide_lan_peer(&mut active, false, p2, &msg1), LanPeerDecision::AcceptNewPeer);
        assert_eq!(active, Some(p2));

        // Once established, packets from p1 (even msg1) are dropped.
        assert_eq!(decide_lan_peer(&mut active, true, p1, &msg1), LanPeerDecision::DropWrongPeer);
        assert_eq!(active, Some(p2));
        assert_eq!(decide_lan_peer(&mut active, true, p2, &stray), LanPeerDecision::Accept);
    }

    #[test]
    fn minimum_floor_fps_pacing_and_wait_timeout() {
        // 1. Active content (dirty = true) at 120 FPS with floor_fps = 10 MUST pace at 120 FPS (8.33 ms),
        // never capped down to 10 FPS.
        let p = evaluate_video_pacing(
            120,
            10,
            true,
            Duration::from_millis(8),
            Duration::from_millis(8),
            false,
        );
        assert!(p.encode_now);
        assert_eq!(p.min_interval, Duration::from_micros(1_000_000 / 120));

        // 2. Static screen (dirty = false) with floor_fps = 30 repeats frame at ~33.3 ms instead of dropping to 1 FPS.
        let before_floor = evaluate_video_pacing(
            120,
            30,
            false,
            Duration::from_millis(20),
            Duration::from_millis(20),
            false,
        );
        assert!(!before_floor.encode_now);
        let at_floor = evaluate_video_pacing(
            120,
            30,
            false,
            Duration::from_millis(33),
            Duration::from_millis(33),
            false,
        );
        assert!(at_floor.encode_now);

        // 3. floor_fps = 0 (off) waits for the 1s keepalive when static.
        assert!(!evaluate_video_pacing(
            120,
            0,
            false,
            Duration::from_millis(500),
            Duration::from_millis(500),
            false,
        ).encode_now);
        assert!(evaluate_video_pacing(
            120,
            0,
            false,
            Duration::from_millis(1001),
            Duration::from_millis(1001),
            false,
        ).encode_now);

        // 4. floor_fps > target fps clamps safely to target fps (e.g. target=30, floor=60 -> 30 FPS floor).
        assert!(!evaluate_video_pacing(
            30,
            60,
            false,
            Duration::from_millis(20),
            Duration::from_millis(20),
            false,
        ).encode_now);
        assert!(evaluate_video_pacing(
            30,
            60,
            false,
            Duration::from_millis(33),
            Duration::from_millis(33),
            false,
        ).encode_now);

        // 5. acquire_wait_ms tightens cleanly near the floor deadline and is 0 when dirty.
        assert_eq!(acquire_wait_ms(120, 30, true, Duration::from_millis(5)), 0);
        assert_eq!(acquire_wait_ms(120, 30, false, Duration::from_millis(31)), 2);
        assert_eq!(acquire_wait_ms(120, 0, false, Duration::from_millis(31)), 8);
    }

    #[test]
    fn stream_config_emitter_debounces_rate_blips_and_emits_resolution_change_immediately() {
        let t0 = Instant::now();
        let mut em = StreamConfigEmitter::new();
        let initial = WireStreamConfig {
            config_epoch: 1,
            codec: rv_proto::codec_flags::CODEC_H265,
            width: 2800,
            height: 1752,
            fps: 120,
            bitrate_kbps: 45_000,
        };
        // Initial config emits immediately.
        assert_eq!(em.emit_structural(initial, t0), ConfigEmitAction::Full(initial));
        assert!(!em.needs_structural(initial));

        // Rapid 120 -> 60 -> 120 FPS blip within 450 ms collapses to ZERO rate emissions.
        em.note_rate(60, 30_000, t0 + Duration::from_millis(1600));
        assert_eq!(em.poll_rate(t0 + Duration::from_millis(1800)), ConfigEmitAction::None);
        em.note_rate(120, 45_000, t0 + Duration::from_millis(1850));
        assert_eq!(em.poll_rate(t0 + Duration::from_millis(3000)), ConfigEmitAction::None);

        // Minor bitrate jitter (<10% and <1000 kbps) is suppressed.
        em.note_rate(120, 45_500, t0 + Duration::from_millis(3100));
        assert_eq!(em.poll_rate(t0 + Duration::from_millis(5000)), ConfigEmitAction::None);

        // Settled FPS change emits a RateOnly update (never Full/DisplayConfigChange) once settled + gap elapsed.
        em.note_rate(60, 32_000, t0 + Duration::from_millis(5100));
        assert_eq!(em.poll_rate(t0 + Duration::from_millis(5300)), ConfigEmitAction::None);
        assert_eq!(
            em.poll_rate(t0 + Duration::from_millis(5600)),
            ConfigEmitAction::RateOnly(WireStreamConfig {
                fps: 60,
                bitrate_kbps: 32_000,
                ..initial
            })
        );

        // Hidden resolution step-down (e.g. OpenH264 1278x800) emits Full IMMEDIATELY with zero debounce!
        let step_down = WireStreamConfig {
            config_epoch: 2,
            codec: rv_proto::codec_flags::CODEC_H264,
            width: 1278,
            height: 800,
            fps: 60,
            bitrate_kbps: 12_000,
        };
        assert!(em.needs_structural(step_down));
        assert_eq!(
            em.emit_structural(step_down, t0 + Duration::from_millis(5610)),
            ConfigEmitAction::Full(step_down)
        );
    }

    #[test]
    fn transient_device_reset_error_classifier() {
        assert!(is_transient_device_reset_error("DXGI_ERROR_ACCESS_LOST (0x887A0026)"));
        assert!(is_transient_device_reset_error("CreateTexture2D failed: 0x887a0005 device_removed"));
        assert!(is_transient_device_reset_error("D3D11 device reset after Winlogon switch"));
        assert!(!is_transient_device_reset_error("AMF component init returned AMF_UNEXPECTED"));
        assert!(!is_transient_device_reset_error("encoder output buffer empty"));
    }
}
