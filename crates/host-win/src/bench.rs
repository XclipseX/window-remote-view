//! In-app benchmark (host side): one scripted run of several phases while a client streams.
//!
//! The Windows GUI orchestrates the run (opens a test-pattern window, switches phases on a timer)
//! by sending `{"cmd":"bench","action":"start|phase|stop|cancel",...}` lines; this module records,
//! per phase, what the pipeline did (capture / convert / encode times, frame sizes, fps stats,
//! GPU engine utilisation, CPU / RAM / VRAM, link counters ...), asks the Android client to record
//! its side (`ControlMessage::BenchCommand`, results come back as `bench-android.json` log chunks),
//! and finally writes `bench-<time>.json` / `.md` and emits a `bench` event with the whole report.
//!
//! Safety: nothing here touches saved settings. A/B overrides (`RV_AMF_INPUT`-style input path,
//! game priority) are process-local statics that are reverted on stop / cancel / drop of the run.
//! When no run is active every hook is a single relaxed atomic load.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bench_sys::{SysSample, Sampler};

/// Hard cap on the samples kept per series and phase (a phase is seconds long; this is a leak guard).
const MAX_SAMPLES: usize = 60_000;
/// How long `stop` waits for the Android results before writing the report without them.
const ANDROID_WAIT: Duration = Duration::from_secs(8);
/// Name the Android client uploads its results under (`LogChunk::name`).
pub const ANDROID_REPORT_NAME: &str = "bench-android.json";

// ------------------------------------------------------------------ commands

/// GUI -> worker benchmark control (`{"cmd":"bench",...}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchCmd {
    Start,
    /// Begin a new phase (closes the previous one). `amf_input` = `Some("nv12"|"bgra")` forces the
    /// AMF input path for this phase, `game_priority` = `Some(bool)` overrides GPU priority; both
    /// `None` = baseline (what the user's settings say). Either override rebuilds the capture+encoder.
    Phase { name: String, variant: String, amf_input: Option<String>, game_priority: Option<bool>, amf_pipeline: Option<bool>, amf_depth: Option<u8>, gpu_sync: Option<bool>, intra_refresh: Option<u32>, amf_drain: Option<bool> },
    Stop,
    Cancel,
}

/// Parses the fields of a `{"cmd":"bench",...}` object.
pub fn parse_cmd(v: &Value) -> Result<BenchCmd, String> {
    let action = v.get("action").and_then(Value::as_str).ok_or("field `action` missing")?;
    match action {
        "start" => Ok(BenchCmd::Start),
        "stop" => Ok(BenchCmd::Stop),
        "cancel" => Ok(BenchCmd::Cancel),
        "phase" => {
            let clean = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ' | '.')).take(40).collect::<String>();
            let name = clean(v.get("name").and_then(Value::as_str).ok_or("field `name` missing")?);
            if name.is_empty() {
                return Err("phase name is empty".into());
            }
            let variant = clean(v.get("variant").and_then(Value::as_str).unwrap_or("A"));
            let amf_input = match v.get("amf_input").and_then(Value::as_str) {
                None | Some("") | Some("default") => None,
                Some(s) if s.eq_ignore_ascii_case("nv12") => Some("nv12".to_string()),
                Some(s) if s.eq_ignore_ascii_case("bgra") => Some("bgra".to_string()),
                Some(o) => return Err(format!("amf_input must be nv12|bgra, got `{o}`")),
            };
            let game_priority = v.get("game_priority").and_then(Value::as_bool);
            let amf_pipeline = v.get("amf_pipeline").and_then(Value::as_bool);
            let amf_depth = match v.get("amf_depth").and_then(Value::as_u64) {
                None | Some(0) => None,
                Some(d @ 1..=4) => Some(d as u8),
                Some(d) => return Err(format!("amf_depth must be 1..4, got {d}")),
            };
            let gpu_sync = v.get("gpu_sync").and_then(Value::as_bool);
            // `intra_refresh_frames`: 0 = intra refresh off for the phase, 8..=1200 = that full-cycle length.
            let intra_refresh = match v.get("intra_refresh_frames").and_then(Value::as_u64) {
                None => None,
                Some(0) => Some(0),
                Some(n @ 8..=1200) => Some(n as u32),
                Some(n) => return Err(format!("intra_refresh_frames must be 0 or 8..1200, got {n}")),
            };
            let amf_drain = v.get("amf_drain").and_then(Value::as_bool);
            Ok(BenchCmd::Phase { name, variant, amf_input, game_priority, amf_pipeline, amf_depth, gpu_sync, intra_refresh, amf_drain })
        }
        o => Err(format!("unknown bench action `{o}`")),
    }
}

// ------------------------------------------------------------------ process-wide switches

static ACTIVE: AtomicBool = AtomicBool::new(false);
/// 0 = no override, 1 = force NV12, 2 = force BGRA (read by the AMF encoder at creation).
static AMF_INPUT_OVERRIDE: AtomicU8 = AtomicU8::new(0);
/// 0 = no override, 1 = force on, 2 = force off.
static GAME_PRIORITY_OVERRIDE: AtomicU8 = AtomicU8::new(0);
/// 0 = no override, 1 = force pipelined AMF submit, 2 = force synchronous.
static AMF_PIPELINE_OVERRIDE: AtomicU8 = AtomicU8::new(0);
/// 0 = no override, 1..=4 = force that AMF pipeline depth.
static AMF_DEPTH_OVERRIDE: AtomicU8 = AtomicU8::new(0);
/// 0 = no override, 1 = force intra refresh off, n >= 8 = force that full-cycle length (frames).
static INTRA_REFRESH_OVERRIDE: AtomicU32 = AtomicU32::new(0);
/// 0 = no override, 1 = force dedicated AMF drain thread on, 2 = force legacy polling off (`gradient/G`).
static AMF_DRAIN_OVERRIDE: AtomicU8 = AtomicU8::new(0);
/// A `tear*` phase is running: the capture samples every converted NV12 frame (see [`on_tear_check`]).
static TEAR_ACTIVE: AtomicBool = AtomicBool::new(false);
static REBUILD: AtomicBool = AtomicBool::new(false);
static ANDROID_SENT: AtomicU64 = AtomicU64::new(0);

type Outbox = Vec<(u8, u8, u16)>;
static OUTBOX: Mutex<Outbox> = Mutex::new(Vec::new());
static NOTES: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
static RUN: Mutex<Option<Run>> = Mutex::new(None);
static ANDROID_JSON: Mutex<Option<String>> = Mutex::new(None);
static LAN_COUNTERS: Mutex<Option<Arc<rv_session::udp::UdpCounters>>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// `Some(true)` = force the BGRA AMF input path, `Some(false)` = force NV12, `None` = env / default.
pub fn amf_input_override() -> Option<bool> {
    match AMF_INPUT_OVERRIDE.load(Ordering::Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// `Some(true)` = force pipelined AMF submit, `Some(false)` = force synchronous, `None` = env / default.
pub fn amf_pipeline_override() -> Option<bool> {
    match AMF_PIPELINE_OVERRIDE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// `Some(depth 1..=4)` while a benchmark phase forces the AMF pipeline depth.
pub fn amf_depth_override() -> Option<usize> {
    match AMF_DEPTH_OVERRIDE.load(Ordering::Relaxed) {
        d @ 1..=4 => Some(usize::from(d)),
        _ => None,
    }
}

/// `Some(0)` = a benchmark phase forces intra refresh off, `Some(n)` = forces a cycle of `n` frames, `None` = env / default.
pub fn intra_refresh_override() -> Option<u32> {
    match INTRA_REFRESH_OVERRIDE.load(Ordering::Relaxed) {
        0 => None,
        1 => Some(0),
        n => Some(n),
    }
}

/// `Some(true)` = force dedicated AMF drain thread on, `Some(false)` = force legacy polling (`gradient/G`), `None` = env / default.
pub fn amf_drain_override() -> Option<bool> {
    match AMF_DRAIN_OVERRIDE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// True during a benchmark `tear*` phase (the GUI shows flat alternating colours; the capture checks them).
#[inline]
pub fn tear_active() -> bool {
    TEAR_ACTIVE.load(Ordering::Relaxed)
}

/// `Some(on)` while a phase overrides `game_priority`; `None` = user setting.
pub fn game_priority_override() -> Option<bool> {
    match GAME_PRIORITY_OVERRIDE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// The capture + encoder must be rebuilt (an A/B override changed). Consumed by the video thread.
pub fn take_rebuild() -> bool {
    REBUILD.swap(false, Ordering::SeqCst)
}

/// Android commands queued for the session loop (`(action, phase, secs)`).
pub fn take_outbox() -> Outbox {
    std::mem::take(&mut *lock(&OUTBOX))
}

/// The session loop delivered the queued command to `n` established clients.
pub fn delivered(n: usize) {
    if n > 0 {
        ANDROID_SENT.fetch_add(n as u64, Ordering::SeqCst);
    }
}

/// Static facts worth putting in a report (AMF read-back, DSCP, USB speed, encoder ...). Cheap,
/// always recorded (a handful of calls per encoder / link creation).
pub fn note(key: &str, value: impl Into<String>) {
    lock(&NOTES).insert(key.to_string(), value.into());
}

pub fn register_lan_counters(c: Arc<rv_session::udp::UdpCounters>) {
    *lock(&LAN_COUNTERS) = Some(c);
}

/// The Android client's result file arrived (`LogChunk` name [`ANDROID_REPORT_NAME`]).
pub fn set_android_json(data: &[u8]) {
    *lock(&ANDROID_JSON) = Some(String::from_utf8_lossy(data).into_owned());
}

fn reset_overrides() {
    AMF_INPUT_OVERRIDE.store(0, Ordering::SeqCst);
    GAME_PRIORITY_OVERRIDE.store(0, Ordering::SeqCst);
    AMF_PIPELINE_OVERRIDE.store(0, Ordering::SeqCst);
    AMF_DEPTH_OVERRIDE.store(0, Ordering::SeqCst);
    INTRA_REFRESH_OVERRIDE.store(0, Ordering::SeqCst);
    AMF_DRAIN_OVERRIDE.store(0, Ordering::SeqCst);
    TEAR_ACTIVE.store(false, Ordering::SeqCst);
    crate::gpu_sync::set_sync_override(None);
}

// ------------------------------------------------------------------ statistics (pure)

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Dist {
    pub n: usize,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

/// Nearest-rank percentile of an ascending slice.
pub fn percentile(sorted: &[f32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    f64::from(sorted[rank.clamp(1, sorted.len()) - 1])
}

pub fn dist(v: &[f32]) -> Dist {
    if v.is_empty() {
        return Dist::default();
    }
    let mut s: Vec<f32> = v.iter().copied().filter(|x| x.is_finite()).collect();
    if s.is_empty() {
        return Dist::default();
    }
    s.sort_by(|a, b| a.total_cmp(b));
    let mean = s.iter().map(|&x| f64::from(x)).sum::<f64>() / s.len() as f64;
    Dist { n: s.len(), mean, p50: percentile(&s, 50.0), p95: percentile(&s, 95.0), p99: percentile(&s, 99.0), max: f64::from(s.last().copied().unwrap_or(0.0)) }
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub fn dist_json(d: &Dist) -> Value {
    json!({"n": d.n, "mean": r2(d.mean), "p50": r2(d.p50), "p95": r2(d.p95), "p99": r2(d.p99), "max": r2(d.max)})
}

/// Share (%) of finite samples exceeding `1.5 * p50`: flags bimodal encode latency (e.g. a second peak
/// one frame period later when AMF output draining is coupled to the capture loop).
pub fn bimodal_ratio_pct(v: &[f32]) -> f64 {
    let d = dist(v);
    if d.n == 0 || d.p50 <= 0.0 {
        return 0.0;
    }
    let thresh = d.p50 * 1.5;
    let hi = v.iter().copied().filter(|x| x.is_finite() && f64::from(*x) > thresh).count();
    100.0 * hi as f64 / d.n as f64
}

/// Frame pacing of the frames actually sent: gaps above 500 ms (static screen) are excluded, like
/// `frame_stats.rs`. Returns (fps_avg, fps_low1 (1 % low), mean_ms, std_ms, var_ms2).
pub fn frame_summary(intervals_ms: &[f32]) -> (f64, f64, f64, f64, f64) {
    let mut a: Vec<f64> = intervals_ms.iter().map(|&x| f64::from(x)).filter(|&d| d > 0.0 && d <= 500.0).collect();
    if a.is_empty() {
        return (0.0, 0.0, 0.0, 0.0, 0.0);
    }
    let n = a.len() as f64;
    let mean = a.iter().sum::<f64>() / n;
    let var = a.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / n;
    a.sort_by(|x, y| y.total_cmp(x));
    let k = a.len().div_ceil(100).max(1);
    let worst = a[..k].iter().sum::<f64>() / k as f64;
    (1000.0 / mean, if worst > 0.0 { 1000.0 / worst } else { 0.0 }, mean, var.sqrt(), var)
}

/// Approximate percentile (upper bucket edge, microseconds) of a cumulative histogram delta.
pub fn hist_percentile_us(delta: &[u64], edges_us: &[u64], p: f64) -> f64 {
    let total: u64 = delta.iter().sum();
    if total == 0 {
        return 0.0;
    }
    let target = ((p / 100.0) * total as f64).ceil() as u64;
    let mut acc = 0;
    for (i, c) in delta.iter().enumerate() {
        acc += c;
        if acc >= target {
            return edges_us.get(i).copied().unwrap_or_else(|| edges_us.last().copied().unwrap_or(0) * 2) as f64;
        }
    }
    0.0
}


// ------------------------------------------------------------------ late-frame attribution (pure)

/// Pipeline stages sampled per frame while a benchmark runs. A sent-frame interval longer than
/// `LATE_FACTOR` x the target interval is blamed on the stage that was slowest (relative to its own median)
/// around that frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Time between two DWM presents (`LastPresentTime`): no new frame came from DWM / the virtual monitor.
    DwmGap = 0,
    /// DWM presented on time but `AcquireNextFrame` returned the frame late (present -> acquire).
    PresentLag,
    /// Capture thread work after the acquire (VideoProcessor convert / copy / release).
    Capture,
    /// A captured frame waited for the video loop (pacing sleep / scheduling) before the encoder submit.
    LoopSched,
    /// AMF submit had to wait for room in a full pipeline.
    Backpressure,
    /// `SubmitInput` call itself (surface wrap + queue).
    Submit,
    /// Submit -> output latency of the encoder (queueing behind the previous frame included).
    EncodeLat,
    /// Encoded frame waiting in the channel for the session loop.
    SessionSched,
    /// `send_video_frame` (packetise + FEC + USB / UDP write).
    SendWrite,
}

pub const STAGES: [Stage; 9] = [
    Stage::DwmGap,
    Stage::PresentLag,
    Stage::Capture,
    Stage::LoopSched,
    Stage::Backpressure,
    Stage::Submit,
    Stage::EncodeLat,
    Stage::SessionSched,
    Stage::SendWrite,
];

impl Stage {
    pub fn key(self) -> &'static str {
        match self {
            Stage::DwmGap => "dwm_present_gap",
            Stage::PresentLag => "dxgi_acquire_lag",
            Stage::Capture => "capture_convert",
            Stage::LoopSched => "video_loop_sched",
            Stage::Backpressure => "amf_backpressure",
            Stage::Submit => "amf_submit",
            Stage::EncodeLat => "amf_output_wait",
            Stage::SessionSched => "session_loop_sched",
            Stage::SendWrite => "send_write",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Stage::DwmGap => "DWM/SudoVDA không present khung mới (DXGI chờ)",
            Stage::PresentLag => "DXGI trả khung muộn sau present",
            Stage::Capture => "capture + chuyển NV12",
            Stage::LoopSched => "khung chờ vòng lặp video (pacing/lịch luồng)",
            Stage::Backpressure => "AMF submit bị chặn (pipeline đầy)",
            Stage::Submit => "AMF SubmitInput",
            Stage::EncodeLat => "chờ output AMF (submit→output)",
            Stage::SessionSched => "khung chờ vòng lặp session",
            Stage::SendWrite => "gửi/USB write",
        }
    }
}

/// Cause bucket for a late interval that no stage explains while the video loop was re-sending the retained
/// frame (idle floor cadence: by design, not a stutter).
pub const CAUSE_IDLE_REPEAT: &str = "idle_floor_repeat";
pub const CAUSE_UNEXPLAINED: &str = "unexplained";
/// An interval is "late" above this multiple of the target frame interval.
pub const LATE_FACTOR: f64 = 1.5;
/// A stage only counts as the culprit when it exceeded its own median by this share of the target interval.
const CULPRIT_MIN_EXCESS: f64 = 0.3;

/// Inter-frame interval histogram edges (ms, upper bounds); a last bucket holds everything above.
pub const HIST_EDGES_MS: [f64; 14] = [4.0, 6.0, 7.0, 8.0, 9.0, 10.0, 12.0, 16.0, 20.0, 25.0, 33.0, 50.0, 100.0, 500.0];

pub fn interval_hist(intervals_ms: &[f32]) -> Vec<u32> {
    let mut h = vec![0u32; HIST_EDGES_MS.len() + 1];
    for &d in intervals_ms {
        let d = f64::from(d);
        let i = HIST_EDGES_MS.iter().position(|&e| d <= e).unwrap_or(HIST_EDGES_MS.len());
        h[i] += 1;
    }
    h
}

pub fn hist_label(i: usize) -> String {
    let lo = if i == 0 { 0.0 } else { HIST_EDGES_MS[i - 1] };
    match HIST_EDGES_MS.get(i) {
        Some(hi) => format!("{lo:.0}-{hi:.0} ms"),
        None => format!(">{lo:.0} ms"),
    }
}

/// Time-ordered `(when, ms)` samples of every stage plus the instants frames were repeated / sent.
#[derive(Default)]
struct StageLog {
    ev: [Vec<(Instant, f32)>; 9],
    repeats: Vec<Instant>,
}

#[derive(Debug, Default, PartialEq)]
pub struct LateSummary {
    pub threshold_ms: f64,
    pub intervals: usize,
    pub late: usize,
    /// Intervals above 500 ms (static screen keepalives), not counted as late.
    pub idle_gaps: usize,
    pub worst_ms: f64,
    /// `(cause key, count)` sorted by count, descending.
    pub causes: Vec<(String, usize)>,
}

fn median(v: &[(Instant, f32)]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s: Vec<f32> = v.iter().map(|x| x.1).collect();
    s.sort_by(|a, b| a.total_cmp(b));
    f64::from(s[s.len() / 2])
}

/// Blames every late interval (consecutive `sent` instants further apart than `LATE_FACTOR x target_ms`) on a stage.
/// For each late interval `(t_prev, t]` the stage events inside `(t_prev - target, t]` are compared with the
/// stage's median over the whole phase; the largest excess wins when it is at least `CULPRIT_MIN_EXCESS x target`.
fn attribute_late(sent: &[Instant], log: &StageLog, target_ms: f64) -> LateSummary {
    let threshold = target_ms * LATE_FACTOR;
    let mut out = LateSummary { threshold_ms: threshold, ..Default::default() };
    let med: Vec<f64> = log.ev.iter().map(|v| median(v)).collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let lookback = Duration::from_secs_f64(target_ms.max(0.0) / 1000.0);
    for w in sent.windows(2) {
        let (t0, t1) = (w[0], w[1]);
        let d = t1.saturating_duration_since(t0).as_secs_f64() * 1000.0;
        if d <= 0.0 {
            continue;
        }
        if d > 500.0 {
            out.idle_gaps += 1;
            continue;
        }
        out.intervals += 1;
        if d <= threshold {
            continue;
        }
        out.late += 1;
        out.worst_ms = out.worst_ms.max(d);
        let from = t0.checked_sub(lookback).unwrap_or(t0);
        let mut best: Option<(usize, f64)> = None;
        let mut fresh_frames = 0usize;
        for (i, evs) in log.ev.iter().enumerate() {
            let lo = evs.partition_point(|e| e.0 <= from);
            let hi = evs.partition_point(|e| e.0 <= t1);
            if i == Stage::Capture as usize {
                fresh_frames = hi.saturating_sub(lo);
            }
            let mx = evs[lo..hi].iter().map(|e| f64::from(e.1) - med[i]).fold(f64::NEG_INFINITY, f64::max);
            if mx.is_finite() && best.is_none_or(|b| mx > b.1) {
                best = Some((i, mx));
            }
        }
        let repeated = {
            let lo = log.repeats.partition_point(|e| *e <= from);
            let hi = log.repeats.partition_point(|e| *e <= t1);
            hi > lo
        };
        let key = match best {
            Some((i, ex)) if ex >= target_ms * CULPRIT_MIN_EXCESS => STAGES[i].key(),
            _ if repeated && fresh_frames == 0 => CAUSE_IDLE_REPEAT,
            _ => CAUSE_UNEXPLAINED,
        };
        *counts.entry(key.to_string()).or_default() += 1;
    }
    let mut v: Vec<(String, usize)> = counts.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.causes = v;
    out
}

// ------------------------------------------------------------------ recorder

/// Cumulative per-link counters published about once per second by the session loop.
#[derive(Debug, Clone)]
pub struct LinkTick {
    pub at: Instant,
    pub link: &'static str,
    pub rtt_us: Option<u32>,
    pub loss_permille: u16,
    pub decode_us: Option<u32>,
    pub fec_floor: f32,
    pub rate_pct: u32,
    pub dg_out: u64,
    pub bytes_out: u64,
    pub dg_in: u64,
    /// USB only (`LinkStats`).
    pub usb: Option<UsbTick>,
}

#[derive(Debug, Clone)]
pub struct UsbTick {
    pub speed: &'static str,
    pub max_packet_out: u16,
    pub raw_out_bytes: u64,
    pub raw_in_bytes: u64,
    pub write_errors: u64,
    pub write_lat: Vec<u64>,
    pub write_us_total: u64,
    pub write_us_max: u64,
}

#[derive(Default)]
struct LinkAcc {
    first: Option<LinkTick>,
    last: Option<LinkTick>,
    rtt_ms: Vec<f32>,
    loss_permille: Vec<f32>,
    decode_ms: Vec<f32>,
    rate_pct: Vec<f32>,
    fec_floor: Vec<f32>,
}

#[derive(Default, Clone, Copy)]
struct UdpSnap {
    sent: u64,
    would_block: u64,
    errors: u64,
}

struct Phase {
    name: String,
    variant: String,
    overrides: String,
    start: Instant,
    end: Option<Instant>,
    capture_ms: Vec<f32>,
    convert_ms: Vec<f32>,
    encode_ms: Vec<f32>,
    /// Delay between VCN returning `AMF_OK` (drain thread) and `video_thread` picking up the unit.
    drain_pickup_ms: Vec<f32>,
    delta_bytes: Vec<f32>,
    idr_bytes: Vec<f32>,
    total_bytes: u64,
    frames_encoded: u32,
    nv12_frames: u32,
    copy_frames: u32,
    queue_drops: u32,
    send_failures: u32,
    sent_frames: u32,
    intervals_ms: Vec<f32>,
    last_sent: Option<Instant>,
    sys_n: u32,
    cpu_proc: Vec<f32>,
    cpu_sys: Vec<f32>,
    ram_used_mb: Vec<f32>,
    proc_ws_mb: Vec<f32>,
    gpu_total: BTreeMap<String, (f64, f64)>,
    gpu_own: BTreeMap<String, (f64, f64)>,
    vram: Vec<crate::bench_sys::VramInfo>,
    links: BTreeMap<&'static str, LinkAcc>,
    udp_first: Option<UdpSnap>,
    udp_last: Option<UdpSnap>,
    notes: BTreeMap<String, String>,
    /// DXGI updates that carried only a pointer change / no changed pixel region (never encoded).
    skipped_pointer: u32,
    skipped_noop: u32,
    /// Frames with dirty-rect info, their summed changed-area share (%) and share of tiny ones (< 0.1 %).
    dirty_frames: u32,
    dirty_area_pct_sum: f64,
    dirty_tiny: u32,
    dirty_rects_sum: u64,
    /// Bounding box of every dirty rect seen in the phase (l, t, r, b), screen pixels.
    dirty_bbox: Option<[i32; 4]>,
    /// Instants of the sent frames (parallel to `intervals_ms`, one more entry) and per-stage samples.
    sent_times: Vec<Instant>,
    stages: StageLog,
    /// `tear*` phase: frames sampled / found non-uniform, distinct flat colours seen, first few torn examples.
    tear_checked: u32,
    tear_torn: u32,
    tear_colors: Vec<crate::gpu_sync::Yuv>,
    tear_examples: Vec<String>,
    /// GPU sync / slot counters at phase start and end (the report shows the delta).
    sync0: crate::gpu_sync::Counters,
    sync1: Option<crate::gpu_sync::Counters>,
    sync_on: bool,
    /// Resilience counters at phase start and end (IDR requests, dropped encoded frames ...).
    health0: crate::health::Counters,
    health1: Option<crate::health::Counters>,
    /// DWM presents seen / presents spaced closer than ~60 % of the refresh interval (uncapped game
    /// presenting faster than the monitor), and acquires that folded several presents together.
    presents: u32,
    presents_fast: u32,
    acquires_multi: u32,
    refresh_hz: u32,
}

impl Phase {
    fn new(name: &str, variant: &str, overrides: String, now: Instant, baseline: &BTreeMap<&'static str, LinkTick>) -> Self {
        let mut links: BTreeMap<&'static str, LinkAcc> = BTreeMap::new();
        for (k, t) in baseline {
            links.entry(k).or_default().first = Some(t.clone());
        }
        let udp = udp_snap();
        Self {
            name: name.into(),
            variant: variant.into(),
            overrides,
            start: now,
            end: None,
            capture_ms: Vec::new(),
            convert_ms: Vec::new(),
            encode_ms: Vec::new(),
            drain_pickup_ms: Vec::new(),
            delta_bytes: Vec::new(),
            idr_bytes: Vec::new(),
            total_bytes: 0,
            frames_encoded: 0,
            nv12_frames: 0,
            copy_frames: 0,
            queue_drops: 0,
            send_failures: 0,
            sent_frames: 0,
            intervals_ms: Vec::new(),
            last_sent: None,
            sys_n: 0,
            cpu_proc: Vec::new(),
            cpu_sys: Vec::new(),
            ram_used_mb: Vec::new(),
            proc_ws_mb: Vec::new(),
            gpu_total: BTreeMap::new(),
            gpu_own: BTreeMap::new(),
            vram: Vec::new(),
            links,
            udp_first: udp,
            udp_last: udp,
            notes: BTreeMap::new(),
            skipped_pointer: 0,
            skipped_noop: 0,
            dirty_frames: 0,
            dirty_area_pct_sum: 0.0,
            dirty_tiny: 0,
            dirty_rects_sum: 0,
            dirty_bbox: None,
            sent_times: Vec::new(),
            stages: StageLog::default(),
            tear_checked: 0,
            tear_torn: 0,
            tear_colors: Vec::new(),
            tear_examples: Vec::new(),
            sync0: crate::gpu_sync::counters(),
            sync1: None,
            sync_on: crate::gpu_sync::sync_enabled(),
            health0: crate::health::counters(),
            health1: None,
            presents: 0,
            presents_fast: 0,
            acquires_multi: 0,
            refresh_hz: 0,
        }
    }

    fn secs(&self) -> f64 {
        self.end.unwrap_or_else(Instant::now).saturating_duration_since(self.start).as_secs_f64()
    }
}

struct Run {
    id: String,
    started_wall: String,
    started: Instant,
    rect: [i32; 4],
    phases: Vec<Phase>,
    last_ticks: BTreeMap<&'static str, LinkTick>,
    timer: Option<crate::bench_sys::TimerRes>,
    timer_before: Option<crate::bench_sys::TimerRes>,
    power: crate::bench_sys::PowerInfo,
    android_expected: bool,
}

fn udp_snap() -> Option<UdpSnap> {
    lock(&LAN_COUNTERS).as_ref().map(|c| UdpSnap {
        sent: c.sent.load(Ordering::Relaxed),
        would_block: c.would_block.load(Ordering::Relaxed),
        errors: c.errors.load(Ordering::Relaxed),
    })
}

fn push_capped(v: &mut Vec<f32>, x: f32) {
    if v.len() < MAX_SAMPLES {
        v.push(x);
    }
}

fn with_phase(f: impl FnOnce(&mut Phase)) {
    if !active() {
        return;
    }
    if let Some(run) = lock(&RUN).as_mut() {
        if let Some(p) = run.phases.last_mut().filter(|p| p.end.is_none()) {
            f(p);
        }
    }
}

// ------------------------------------------------------------------ hooks (called from the pipeline)

/// Capture thread: CPU time spent after a frame was acquired (copy / release) and, on the VideoProcessor
/// path, the time to submit the BGRA->NV12 conversion. `nv12` = the frame left capture as NV12.
pub fn on_capture(capture_ms: f64, convert_ms: Option<f64>, nv12: bool) {
    on_stage(Stage::Capture, capture_ms);
    with_phase(|p| {
        push_capped(&mut p.capture_ms, capture_ms as f32);
        if let Some(c) = convert_ms {
            push_capped(&mut p.convert_ms, c as f32);
        }
        if nv12 {
            p.nv12_frames += 1;
        } else {
            p.copy_frames += 1;
        }
    });
}

/// One timing sample of a pipeline stage (see [`Stage`]); used to blame late frames in the report.
pub fn on_stage(stage: Stage, ms: f64) {
    with_phase(|p| {
        let v = &mut p.stages.ev[stage as usize];
        if v.len() < MAX_SAMPLES {
            v.push((Instant::now(), ms as f32));
        }
    });
}

/// Capture thread, `tear*` phase: one converted NV12 frame was sampled (`px` = 12 sampled pixels) and
/// found uniform (`torn == false`) or not.
pub fn on_tear_check(torn: bool, px: &[crate::gpu_sync::Yuv]) {
    with_phase(|p| {
        p.tear_checked += 1;
        if let Some(first) = px.first() {
            if !p.tear_colors.iter().any(|c| crate::gpu_sync::same_color(*c, *first, 12)) && p.tear_colors.len() < 32 {
                p.tear_colors.push(*first);
            }
        }
        if torn {
            p.tear_torn += 1;
            if p.tear_examples.len() < 5 {
                let f = |v: &crate::gpu_sync::Yuv| format!("{}/{}/{}", v.0, v.1, v.2);
                // rows are 4 samples each: top, middle, bottom
                let rows: Vec<String> = px.chunks(4).map(|c| c.first().map(f).unwrap_or_default()).collect();
                p.tear_examples.push(format!("khung #{} Y/U/V trên|giữa|dưới = {}", p.tear_checked, rows.join(" | ")));
            }
        }
    });
}

/// Capture thread: one DWM present as seen by DXGI (`gap_ms` = spacing to the previous one, per folded
/// present; `refresh_hz` of the output, 0 = unknown; `folded` = presents merged into this acquire).
pub fn on_present(gap_ms: Option<f64>, refresh_hz: u32, folded: u32) {
    with_phase(|p| {
        p.presents += 1;
        p.refresh_hz = refresh_hz;
        if folded > 1 {
            p.acquires_multi += 1;
        }
        if let (Some(g), true) = (gap_ms, refresh_hz > 0) {
            if g < 0.6 * 1000.0 / f64::from(refresh_hz) {
                p.presents_fast += 1;
            }
        }
    });
}

/// Video thread: the retained frame was encoded again (idle floor cadence, nothing new from DWM).
pub fn on_repeat() {
    with_phase(|p| {
        if p.stages.repeats.len() < MAX_SAMPLES {
            p.stages.repeats.push(Instant::now());
        }
    });
}

/// Capture thread: DXGI delivered an update that is never encoded (`pointer` = cursor-only, else a present
/// that changed no pixel region).
pub fn on_capture_skip(pointer: bool) {
    with_phase(|p| {
        if pointer {
            p.skipped_pointer += 1;
        } else {
            p.skipped_noop += 1;
        }
    });
}

/// Capture thread: dirty rectangles (`[l, t, r, b]`) of a delivered frame on a `size` screen. Explains why a
/// "static" screen still produces frames (which region keeps changing, and how big it is).
pub fn on_dirty(rects: &[[i32; 4]], size: (u32, u32)) {
    with_phase(|p| {
        let total = (f64::from(size.0) * f64::from(size.1)).max(1.0);
        let area: f64 = rects.iter().map(|r| f64::from((r[2] - r[0]).max(0)) * f64::from((r[3] - r[1]).max(0))).sum();
        let pct = (100.0 * area / total).min(100.0);
        p.dirty_frames += 1;
        p.dirty_area_pct_sum += pct;
        p.dirty_rects_sum += rects.len() as u64;
        if pct < 0.1 {
            p.dirty_tiny += 1;
        }
        for r in rects {
            p.dirty_bbox = Some(match p.dirty_bbox {
                None => *r,
                Some(b) => [b[0].min(r[0]), b[1].min(r[1]), b[2].max(r[2]), b[3].max(r[3])],
            });
        }
    });
}

/// Video thread: one `encode()` call that produced `bytes` (0 = no output yet).
pub fn on_encode(encode_ms: f64, bytes: usize, key: bool) {
    on_stage(Stage::EncodeLat, encode_ms);
    with_phase(|p| {
        push_capped(&mut p.encode_ms, encode_ms as f32);
        if bytes > 0 {
            p.frames_encoded += 1;
            p.total_bytes += bytes as u64;
            push_capped(if key { &mut p.idr_bytes } else { &mut p.delta_bytes }, bytes as f32);
        }
    });
}

/// Video thread: delay (ms) between `vcn_done` (stamped in `rv-amf-drain` on `AMF_OK`) and `video_thread` pickup.
pub fn on_encode_pickup(pickup_ms: f64) {
    with_phase(|p| {
        push_capped(&mut p.drain_pickup_ms, pickup_ms as f32);
    });
}

/// Video thread: the frame could not be queued towards the session loop.
pub fn on_queue_drop() {
    with_phase(|p| p.queue_drops += 1);
}

/// Session loop: a frame was handed to at least one client / the send failed.
/// `chan_ms` = time the frame waited in the video->session channel, `send_ms` = duration of the send call.
pub fn on_frame_sent(ok: bool, chan_ms: f64, send_ms: f64) {
    if active() {
        on_stage(Stage::SessionSched, chan_ms);
        on_stage(Stage::SendWrite, send_ms);
    }
    with_phase(|p| {
        if !ok {
            p.send_failures += 1;
            return;
        }
        let now = Instant::now();
        if let Some(prev) = p.last_sent {
            push_capped(&mut p.intervals_ms, now.saturating_duration_since(prev).as_secs_f64() as f32 * 1000.0);
        }
        if p.sent_times.len() < MAX_SAMPLES {
            p.sent_times.push(now);
        }
        p.last_sent = Some(now);
        p.sent_frames += 1;
    });
}

/// Session loop, about once per second per established link.
pub fn link_tick(t: LinkTick) {
    if !active() {
        return;
    }
    if let Some(run) = lock(&RUN).as_mut() {
        run.last_ticks.insert(t.link, t.clone());
        if let Some(p) = run.phases.last_mut().filter(|p| p.end.is_none()) {
            let a = p.links.entry(t.link).or_default();
            if a.first.is_none() {
                a.first = Some(t.clone());
            }
            if let Some(r) = t.rtt_us {
                push_capped(&mut a.rtt_ms, r as f32 / 1000.0);
            }
            if let Some(d) = t.decode_us {
                push_capped(&mut a.decode_ms, d as f32 / 1000.0);
            }
            push_capped(&mut a.loss_permille, f32::from(t.loss_permille));
            push_capped(&mut a.rate_pct, t.rate_pct as f32);
            push_capped(&mut a.fec_floor, t.fec_floor);
            a.last = Some(t);
            p.udp_last = udp_snap();
        }
    }
}

fn add_sys(p: &mut Phase, s: &SysSample) {
    p.sys_n += 1;
    push_capped(&mut p.cpu_proc, s.proc_cpu_pct as f32);
    push_capped(&mut p.cpu_sys, s.sys_cpu_pct as f32);
    push_capped(&mut p.ram_used_mb, s.ram_used_mb as f32);
    push_capped(&mut p.proc_ws_mb, s.proc_ws_mb as f32);
    for (src, dst) in [(&s.gpu_total, &mut p.gpu_total), (&s.gpu_own, &mut p.gpu_own)] {
        for (k, v) in src {
            let e = dst.entry(k.clone()).or_insert((0.0, 0.0));
            e.0 += v;
            e.1 = e.1.max(*v);
        }
    }
    if !s.vram.is_empty() {
        p.vram = s.vram.clone();
    }
}

// ------------------------------------------------------------------ report (pure)

fn series_json(v: &[f32]) -> Value {
    let d = dist(v);
    json!({"mean": r2(d.mean), "max": r2(d.max), "p95": r2(d.p95)})
}

fn gpu_json(m: &BTreeMap<String, (f64, f64)>, n: u32) -> Value {
    let n = f64::from(n.max(1));
    let mut o = serde_json::Map::new();
    for (k, (sum, max)) in m {
        o.insert(k.clone(), json!({"mean": r2(sum / n), "max": r2(*max)}));
    }
    Value::Object(o)
}

fn link_json(a: &LinkAcc) -> Value {
    let (Some(f), Some(l)) = (&a.first, &a.last) else { return Value::Null };
    let secs = l.at.saturating_duration_since(f.at).as_secs_f64().max(0.001);
    let mut o = json!({
        "secs": r2(secs),
        "rtt_ms": dist_json(&dist(&a.rtt_ms)),
        "decode_ms_client": dist_json(&dist(&a.decode_ms)),
        "loss_permille": series_json(&a.loss_permille),
        "aimd_rate_pct": series_json(&a.rate_pct),
        "fec_floor": series_json(&a.fec_floor),
        "packets_per_s": r2(l.dg_out.saturating_sub(f.dg_out) as f64 / secs),
        "mbps_out": r2(l.bytes_out.saturating_sub(f.bytes_out) as f64 * 8.0 / 1e6 / secs),
    });
    if let (Some(fu), Some(lu)) = (&f.usb, &l.usb) {
        let delta: Vec<u64> = lu.write_lat.iter().zip(fu.write_lat.iter()).map(|(a, b)| a.saturating_sub(*b)).collect();
        let n: u64 = delta.iter().sum();
        let edges = &rv_usb_link::WRITE_LAT_EDGES_US;
        o["usb"] = json!({
            "link_speed": lu.speed,
            "bulk_out_max_packet": lu.max_packet_out,
            "throughput_mbps": r2(lu.raw_out_bytes.saturating_sub(fu.raw_out_bytes) as f64 * 8.0 / 1e6 / secs),
            "in_mbps": r2(lu.raw_in_bytes.saturating_sub(fu.raw_in_bytes) as f64 * 8.0 / 1e6 / secs),
            "writes": n,
            "write_ms_mean": r2(if n > 0 { lu.write_us_total.saturating_sub(fu.write_us_total) as f64 / n as f64 / 1000.0 } else { 0.0 }),
            "write_ms_p50": r2(hist_percentile_us(&delta, edges, 50.0) / 1000.0),
            "write_ms_p95": r2(hist_percentile_us(&delta, edges, 95.0) / 1000.0),
            "write_ms_p99": r2(hist_percentile_us(&delta, edges, 99.0) / 1000.0),
            "write_ms_max_since_link_open": r2(lu.write_us_max as f64 / 1000.0),
            "write_errors": lu.write_errors.saturating_sub(fu.write_errors),
        });
    }
    o
}

fn phase_json(p: &Phase) -> Value {
    let secs = p.secs().max(0.001);
    let (fps_avg, low1, mean, std, var) = frame_summary(&p.intervals_ms);
    let path = match (p.nv12_frames, p.copy_frames) {
        (0, 0) => "none",
        (_, 0) => "VideoProcessor NV12",
        (0, _) => "BGRA copy",
        _ => "mixed",
    };
    let all_frames: Vec<f32> = p.delta_bytes.iter().chain(p.idr_bytes.iter()).copied().collect();
    let kb = |v: &[f32]| -> Vec<f32> { v.iter().map(|b| b / 1024.0).collect() };
    let mut links = serde_json::Map::new();
    for (k, a) in &p.links {
        links.insert((*k).to_string(), link_json(a));
    }
    let lan_udp = match (p.udp_first, p.udp_last) {
        (Some(f), Some(l)) => json!({
            "sent": l.sent.saturating_sub(f.sent),
            "send_would_block": l.would_block.saturating_sub(f.would_block),
            "send_errors": l.errors.saturating_sub(f.errors),
        }),
        _ => Value::Null,
    };
    let target_fps = p.notes.get("stream.fps").and_then(|v| v.trim().parse::<f64>().ok()).filter(|f| *f >= 1.0).unwrap_or(120.0);
    let target_ms = 1000.0 / target_fps;
    let late = attribute_late(&p.sent_times, &p.stages, target_ms);
    let hist = interval_hist(&p.intervals_ms);
    let hist_total = hist.iter().sum::<u32>().max(1);
    let mut stages_j = serde_json::Map::new();
    for st in STAGES {
        let v: Vec<f32> = p.stages.ev[st as usize].iter().map(|e| e.1).collect();
        stages_j.insert(st.key().to_string(), dist_json(&dist(&v)));
    }
    json!({
        "name": p.name, "variant": p.variant, "overrides": p.overrides, "secs": r2(secs),
        "late": {
            "target_fps": r2(target_fps),
            "threshold_ms": r2(late.threshold_ms),
            "intervals": late.intervals,
            "late": late.late,
            "late_pct": r2(100.0 * late.late as f64 / late.intervals.max(1) as f64),
            "idle_gaps_over_500ms": late.idle_gaps,
            "worst_ms": r2(late.worst_ms),
            "repeat_frames": p.stages.repeats.len(),
            "causes": late.causes.iter().map(|(k, n)| (k.clone(), json!(n))).collect::<serde_json::Map<String, Value>>(),
            "interval_hist": hist.iter().enumerate().map(|(i, n)| json!({"bucket": hist_label(i), "n": n, "pct": r2(100.0 * f64::from(*n) / f64::from(hist_total))})).collect::<Vec<_>>(),
            "stage_ms": Value::Object(stages_j),
        },
        "capture": {
            "path": path, "nv12_frames": p.nv12_frames, "copy_frames": p.copy_frames,
            "capture_ms": dist_json(&dist(&p.capture_ms)),
            "convert_ms": dist_json(&dist(&p.convert_ms)),
            "skipped_pointer_per_s": r2(f64::from(p.skipped_pointer) / secs),
            "skipped_noop_per_s": r2(f64::from(p.skipped_noop) / secs),
            "dirty": {
                "frames_per_s": r2(f64::from(p.dirty_frames) / secs),
                "area_pct_mean": r2(p.dirty_area_pct_sum / f64::from(p.dirty_frames.max(1))),
                "tiny_pct": r2(100.0 * f64::from(p.dirty_tiny) / f64::from(p.dirty_frames.max(1))),
                "rects_mean": r2(p.dirty_rects_sum as f64 / f64::from(p.dirty_frames.max(1))),
                "bbox": p.dirty_bbox.map_or(Value::Null, |b| json!(b)),
            },
        },
        "encode": {
            "encode_ms": dist_json(&dist(&p.encode_ms)),
            "bimodal_gt_1_5x_p50_pct": r2(bimodal_ratio_pct(&p.encode_ms)),
            "vcn_to_engine_ms": dist_json(&dist(&p.drain_pickup_ms)),
            "frames": p.frames_encoded,
            "bitrate_kbps": r2(p.total_bytes as f64 * 8.0 / 1000.0 / secs),
            "frame_kb": dist_json(&dist(&kb(&all_frames))),
            "delta_kb": dist_json(&dist(&kb(&p.delta_bytes))),
            "idr_count": p.idr_bytes.len(),
            "idr_kb": dist_json(&dist(&kb(&p.idr_bytes))),
        },
        "send": {
            "fps_sent": r2(f64::from(p.sent_frames) / secs),
            "fps_avg": r2(fps_avg), "fps_low1": r2(low1),
            "frame_ms_mean": r2(mean), "frame_ms_std": r2(std), "frame_ms_var": r2(var),
            "queue_drops": p.queue_drops, "send_failures": p.send_failures,
            "drop_pct": r2(100.0 * f64::from(p.queue_drops + p.send_failures) / f64::from((p.frames_encoded + p.queue_drops).max(1))),
        },
        "system": {
            "samples": p.sys_n,
            "cpu_process_pct": series_json(&p.cpu_proc),
            "cpu_system_pct": series_json(&p.cpu_sys),
            "ram_used_mb": series_json(&p.ram_used_mb),
            "process_working_set_mb": series_json(&p.proc_ws_mb),
            "vram": p.vram.iter().map(|v| json!({"adapter": v.name, "used_mb": r2(v.used_mb), "budget_mb": r2(v.budget_mb)})).collect::<Vec<_>>(),
            "gpu_engine_total": gpu_json(&p.gpu_total, p.sys_n),
            "gpu_engine_own": gpu_json(&p.gpu_own, p.sys_n),
        },
        "links": Value::Object(links),
        "lan_udp": lan_udp,
        "tear": tear_json(p),
        "gpu_sync": gpu_sync_json(p),
        "resilience": resilience_json(p),
        "source": json!({
            "presents": p.presents,
            "refresh_hz": p.refresh_hz,
            "presents_faster_than_refresh_pct": r2(100.0 * f64::from(p.presents_fast) / f64::from(p.presents.max(1))),
            "acquires_with_several_presents_pct": r2(100.0 * f64::from(p.acquires_multi) / f64::from(p.presents.max(1))),
        }),
        "notes": p.notes,
    })
}

fn tear_json(p: &Phase) -> Value {
    if p.tear_checked == 0 {
        return Value::Null;
    }
    json!({
        "checked": p.tear_checked,
        "torn": p.tear_torn,
        "torn_pct": r2(100.0 * f64::from(p.tear_torn) / f64::from(p.tear_checked)),
        "distinct_colors": p.tear_colors.len(),
        "examples": p.tear_examples,
    })
}

fn resilience_json(p: &Phase) -> Value {
    let a = p.health0;
    let b = p.health1.unwrap_or_else(crate::health::counters);
    let d = |x: u64, y: u64| y.saturating_sub(x);
    json!({
        "mechanism": crate::health::mechanism().map_or_else(|| "?".to_string(), |m| m.describe()),
        "idr_requests_received": d(a.idr_req_recv, b.idr_req_recv),
        "idr_granted": d(a.idr_granted, b.idr_granted),
        "idr_coalesced": d(a.idr_coalesced, b.idr_coalesced),
        "idr_deferred_grants": d(a.idr_deferred, b.idr_deferred),
        "encoded_frames_dropped": d(a.enc_dropped, b.enc_dropped),
        "deltas_discarded_waiting_key": d(a.deltas_discarded, b.deltas_discarded),
        "send_failures": d(a.send_failed, b.send_failed),
        "periodic_idr": d(a.periodic_idr, b.periodic_idr),
        "key_flag_mismatch": d(a.key_mismatch, b.key_mismatch),
        "encoder_input_skipped_retried": d(a.enc_skipped, b.enc_skipped),
    })
}

fn gpu_sync_json(p: &Phase) -> Value {
    let a = p.sync0;
    let b = p.sync1.unwrap_or_else(crate::gpu_sync::counters);
    let waits = b.waits.saturating_sub(a.waits);
    json!({
        "enabled": p.sync_on,
        "waits": waits,
        "wait_ms_mean": r2(if waits > 0 { (b.wait_us_total.saturating_sub(a.wait_us_total)) as f64 / waits as f64 / 1000.0 } else { 0.0 }),
        "wait_ms_max_since_start": r2(b.wait_us_max as f64 / 1000.0),
        "timeouts": b.timeouts.saturating_sub(a.timeouts),
        "slot_waits": b.slot_waits.saturating_sub(a.slot_waits),
        "slot_overruns": b.slot_overruns.saturating_sub(a.slot_overruns),
    })
}

fn timer_json(t: &Option<crate::bench_sys::TimerRes>) -> Value {
    t.map_or(Value::Null, |t| json!({"current_ms": r2(t.cur_ms), "finest_ms": r2(t.max_ms), "coarsest_ms": r2(t.min_ms)}))
}

/// Read-back facts for the report header. The live note map describes whatever encoder exists NOW (after the
/// last A/B phase, e.g. `amf.pipeline = synchronous`), so the baseline phase's snapshot (taken when it closed,
/// before any override rebuilt the encoder) wins; per-phase values are in each phase's `notes`.
fn static_notes(run: &Run) -> BTreeMap<String, String> {
    let mut m = lock(&NOTES).clone();
    if let Some(first) = run.phases.first() {
        for (k, v) in &first.notes {
            m.insert(k.clone(), v.clone());
        }
    }
    m.insert("host.power_mode".into(), run.power.mode_summary());
    m.insert("host.power_source".into(), run.power.source_summary());
    m
}

fn build_report(run: &Run, android: Option<Value>, cancelled: bool) -> Value {
    let phases: Vec<Value> = run.phases.iter().map(phase_json).collect();
    let mut rep = json!({
        "version": 1,
        "id": run.id,
        "started": run.started_wall,
        "duration_s": r2(run.started.elapsed().as_secs_f64()),
        "cancelled": cancelled,
        "host": {
            "build": crate::sysinfo::GIT_SHA,
            "version": crate::sysinfo::VERSION,
            "os": crate::sysinfo::os_version(),
            "logical_cpus": crate::bench_sys::cpu_cores(),
            "capture_rect": run.rect,
            "timer_resolution_in_effect": timer_json(&run.timer),
            "timer_resolution_at_start": timer_json(&run.timer_before),
            "game_priority_setting": crate::winperf::game_priority(),
            "power": {
                "mode_summary": run.power.mode_summary(),
                "source_summary": run.power.source_summary(),
                "overlay_name": run.power.overlay_name,
                "overlay_guid": run.power.overlay_guid,
                "scheme_name": run.power.scheme_name,
                "scheme_guid": run.power.scheme_guid,
                "ac_status": run.power.ac_status,
                "battery_pct": run.power.battery_pct,
            },
        },
        "static": static_notes(run),
        "phases": phases,
        "android": android.clone().unwrap_or(Value::Null),
    });
    rep["hints"] = Value::Array(hints(&rep).iter().map(|h| json!({"level": h.level, "item": h.item, "text": h.text})).collect());
    rep
}

// ------------------------------------------------------------------ hints (pure)

#[derive(Debug, Clone, PartialEq)]
pub struct Hint {
    /// `ok`, `info` or `warn`.
    pub level: &'static str,
    /// The open decision it maps to (`OPT-01`, ...) or `-`.
    pub item: &'static str,
    pub text: String,
}

fn num(v: &Value, path: &[&str]) -> Option<f64> {
    let mut c = v;
    for k in path {
        c = c.get(*k)?;
    }
    c.as_f64()
}

fn s<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut c = v;
    for k in path {
        c = c.get(*k)?;
    }
    c.as_str()
}

/// Engine-name aliases per vendor (`engtype_` differs: NVIDIA/Intel `VideoProcessing`/`VideoEncode`, AMD
/// `Video Processor`/`Video Codec Engine`).
pub const ENG_VIDEO_PROC: &[&str] = &["videoprocessing", "videoprocessor"];
pub const ENG_VIDEO_ENC: &[&str] = &["videoencode", "videoencoder", "videocodecengine", "videocodec"];

fn eng_key(k: &str) -> String {
    k.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// Mean busy % of the engine called any of `aliases` (normalised: lower case, letters/digits only) in
/// `p.system.<scope>`; the busiest matching engine wins.
pub fn gpu_mean(p: &Value, scope: &str, aliases: &[&str]) -> Option<f64> {
    let m = p.get("system")?.get(scope)?.as_object()?;
    m.iter()
        .filter(|(k, _)| aliases.contains(&eng_key(k).as_str()))
        .filter_map(|(_, v)| v.get("mean").and_then(Value::as_f64))
        .fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x))))
}

/// Label for an Android phase row: the host phase of the same index (`scroll/A`), else `#idx`.
pub fn android_phase_label(rep: &Value, android_phase: &Value) -> String {
    let Some(i) = android_phase.get("idx").and_then(Value::as_f64) else { return "?".into() };
    let idx = i as usize;
    rep.get("phases")
        .and_then(Value::as_array)
        .and_then(|a| a.get(idx))
        .map(|p| format!("{}/{}", p.get("name").and_then(Value::as_str).unwrap_or("?"), p.get("variant").and_then(Value::as_str).unwrap_or("A")))
        .unwrap_or_else(|| format!("#{idx}"))
}

/// A report value that is a number or a numeric string (`notes` are stored as strings).
fn num_or_str(v: &Value, path: &[&str]) -> Option<f64> {
    let mut c = v;
    for k in path {
        c = c.get(*k)?;
    }
    c.as_f64().or_else(|| c.as_str().and_then(|t| t.trim().parse().ok()))
}

/// One-line reading of the dominant late-frame cause.
fn cause_verdict(key: &str) -> &'static str {
    match key {
        "dwm_present_gap" => "=> giật xuất phát từ nhịp present của DWM/SudoVDA/ứng dụng (không có khung mới để chụp), không phải encoder hay vòng lặp của RemoteView.",
        "dxgi_acquire_lag" => "=> DWM present đúng nhịp nhưng AcquireNextFrame trả muộn: thread capture bị tranh GPU/CPU hoặc DXGI duplication chậm.",
        "capture_convert" => "=> chuyển màu/copy ở capture chậm (GPU bận, xem game_priority / engine 3D).",
        "video_loop_sched" => "=> khung chụp xong phải chờ vòng lặp video (pacing/sleep/lịch luồng): xem timer resolution, ưu tiên luồng.",
        "amf_backpressure" => "=> pipeline AMF đầy lúc submit: encoder chậm hơn nguồn khung (thử RV_AMF_PIPELINE_DEPTH lớn hơn).",
        "amf_submit" => "=> SubmitInput chậm (driver AMF/GPU tranh chấp).",
        "amf_output_wait" => "=> chờ output của encoder (VCN) lâu: nút thắt ở encoder/driver.",
        "session_loop_sched" => "=> khung mã hoá xong nhưng chờ vòng lặp session: lịch luồng session / hàng đợi.",
        "send_write" => "=> gửi/ghi USB-UDP chậm (xem 'Ghi bulk ms' và RTT).",
        "idle_floor_repeat" => "=> chủ yếu là nhịp sàn idle_fps (bình thường).",
        _ => "=> không công đoạn nào nổi bật: có thể do lịch OS nơi không đo được.",
    }
}

/// Baseline bitrate for comparing `gradient/F` (`intra_refresh=off`): uses the mean of non-A gradient
/// phases with intra refresh still on (`B`/`C`/`E`/`G`, falling back to `D` then `A` only if absent)
/// because `gradient/A` runs right after `scroll` and consistently measures ~20% higher bitrate.
pub fn resil_baseline_kbps(phases: &[&Value]) -> Option<(f64, String, String)> {
    let pick = |allow: &[&str]| -> Vec<(&str, f64, &str)> {
        phases
            .iter()
            .filter(|p| s(p, &["name"]) == Some("gradient"))
            .filter_map(|p| {
                let var = s(p, &["variant"]).unwrap_or("A");
                let ov = s(p, &["overrides"]).unwrap_or("");
                if !allow.contains(&var) || ov.contains("intra_refresh=off") {
                    return None;
                }
                let kbps = num(p, &["encode", "bitrate_kbps"]).filter(|k| *k > 0.0)?;
                let mech = s(p, &["resilience", "mechanism"]).unwrap_or("-");
                Some((var, kbps, mech))
            })
            .collect()
    };
    let mut chosen = pick(&["B", "C", "E", "G"]);
    if chosen.is_empty() {
        chosen = pick(&["D"]);
    }
    if chosen.is_empty() {
        chosen = pick(&["A"]);
    }
    if chosen.is_empty() {
        return None;
    }
    let mean = chosen.iter().map(|(_, k, _)| *k).sum::<f64>() / chosen.len() as f64;
    let vars: Vec<&str> = chosen.iter().map(|(v, _, _)| *v).collect();
    let label = if vars.len() == 1 {
        format!("gradient/{}", vars[0])
    } else {
        format!("TB gradient/{}", vars.join(","))
    };
    let mech = chosen[0].2.to_string();
    Some((mean, label, mech))
}

/// Maps measured numbers to the open (c) decisions of `docs/handoff/05-DANH-GIA-DEEP-RESEARCH.md`.
pub fn hints(rep: &Value) -> Vec<Hint> {
    let mut out: Vec<Hint> = Vec::new();
    let mut add = |level: &'static str, item: &'static str, text: String| out.push(Hint { level, item, text });
    let phases: Vec<&Value> = rep.get("phases").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    let motion: Vec<&Value> = phases.iter().copied().filter(|p| s(p, &["name"]).is_some_and(|n| n != "static" && n != "tear") && s(p, &["variant"]).unwrap_or("A") == "A").collect();
    if phases.is_empty() {
        add("warn", "-", "Không có phase nào được ghi (stream không chạy?).".into());
        return out;
    }
    let max_of = |ps: &[&Value], path: &[&str]| ps.iter().filter_map(|p| num(p, path)).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x))));

    // ---- USB link (OPT-05 / OPT-05b)
    let usb_speed = phases.iter().find_map(|p| s(p, &["links", "usb", "usb", "link_speed"]));
    if let Some(speed) = usb_speed {
        if matches!(speed, "high" | "full" | "low") {
            add("warn", "OPT-05", format!("USB link speed={speed} (chỉ USB 2.0) -> nên đổi cáp/cổng USB 3 (SuperSpeed) TRƯỚC khi nghĩ đến nusb/WinUSB async."));
        } else {
            add("ok", "OPT-05", format!("USB link speed={speed}: đường truyền không phải nút thắt. "));
        }
        if let Some(p95) = max_of(&motion, &["links", "usb", "usb", "write_ms_p95"]) {
            if p95 > 4.0 {
                add("warn", "OPT-05", format!("Độ trễ ghi USB bulk p95={p95:.1} ms (>4 ms) -> hàng đợi ghi có thể là nút thắt; cân nhắc nusb/overlapped."));
            } else {
                add("ok", "OPT-05", format!("Độ trễ ghi USB bulk p95={p95:.1} ms: tốt, chưa cần đổi thư viện USB."));
            }
        }
    }

    // ---- GPU engines (OPT-01 / OPT-11 / OPT-12 / OPT-16)
    let max_eng = |ps: &[&Value], scope: &str, aliases: &[&str]| ps.iter().filter_map(|p| gpu_mean(p, scope, aliases)).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x))));
    let has_gpu_counters = phases.iter().any(|p| p.get("system").and_then(|s| s.get("gpu_engine_own")).and_then(Value::as_object).is_some_and(|m| !m.is_empty()));
    if let Some(vp) = max_eng(&motion, "gpu_engine_own", ENG_VIDEO_PROC) {
        let vp3 = max_eng(&motion, "gpu_engine_total", ENG_VIDEO_PROC).unwrap_or(vp);
        if vp >= 15.0 {
            add("warn", "OPT-01", format!("Engine VideoProcessing của RemoteView trung bình {vp:.0}% (tổng {vp3:.0}%) -> cân nhắc OPT-01 (AMF nhận thẳng BGRA) nhưng PHẢI kiểm tra màu (thang xám 0-255) trước."));
        } else if vp >= 5.0 {
            add("info", "OPT-01", format!("VideoProcessing của RemoteView {vp:.0}% (vừa phải): OPT-01 chỉ đáng thử nếu game bị thiếu GPU; so với pha A/B BGRA bên dưới."));
        } else {
            add("ok", "OPT-01", format!("VideoProcessing chỉ {vp:.1}%: lợi ích OPT-01/OPT-11 rất nhỏ, không cần mạo hiểm màu."));
        }
    } else if has_gpu_counters {
        add("info", "OPT-01", "Có bộ đếm GPU Engine nhưng không thấy engine VideoProcessing/Video Processor của RemoteView (driver gộp vào engine khác): không đo được chi phí chuyển màu riêng.".into());
    } else if phases.iter().any(|p| num(p, &["system", "samples"]).unwrap_or(0.0) > 0.0) {
        add("info", "OPT-01", "Không đọc được bộ đếm GPU Engine (PDH) - bật bộ đếm hiệu năng GPU hoặc cập nhật driver.".into());
    }
    if let Some(vce) = max_eng(&motion, "gpu_engine_own", ENG_VIDEO_ENC) {
        if vce >= 85.0 {
            add("warn", "AMF-PIPE", format!("Engine mã hoá video (VCN/Video Codec Engine) bận {vce:.0}% trong pha chuyển động: phần cứng sắp bão hoà, tăng FPS thêm sẽ không còn dư địa."));
        } else {
            add("info", "AMF-PIPE", format!("Engine mã hoá video bận {vce:.0}% trong pha chuyển động: còn dư địa phần cứng; nếu FPS gửi < mục tiêu thì nút thắt là độ trễ nối tiếp (đồng bộ submit→chờ), không phải công suất VCN."));
        }
    }
    if let Some(d3) = max_of(&motion, &["system", "gpu_engine_total", "3D", "mean"]) {
        if d3 >= 90.0 {
            add("warn", "OPT-14", format!("Engine 3D tổng {d3:.0}% (GPU đầy tải): capture/convert có thể bị đói; xem game_priority."));
        }
    }
    if let Some(cp) = max_of(&motion, &["system", "gpu_engine_own", "Copy", "mean"]) {
        if cp >= 10.0 {
            add("info", "OPT-16", format!("Engine Copy của RemoteView {cp:.0}%: có sao chép thừa; GPUView mới chứng minh được OPT-16."));
        }
    }
    for p in &phases {
        if let Some(v) = p.get("system").and_then(|s| s.get("vram")).and_then(Value::as_array) {
            for a in v {
                if let (Some(u), Some(b)) = (num(a, &["used_mb"]), num(a, &["budget_mb"])) {
                    if b > 0.0 && u / b > 0.9 {
                        add("warn", "-", format!("VRAM {} dùng {u:.0}/{b:.0} MB (>90%) -> game có thể bị tràn VRAM.", s(a, &["adapter"]).unwrap_or("?")));
                    }
                }
            }
        }
    }

    // ---- capture path / encode time
    if let Some(p) = phases.iter().find(|p| s(p, &["capture", "path"]) == Some("BGRA copy") && s(p, &["variant"]).unwrap_or("A") == "A") {
        add("info", "OPT-01", format!("Phase `{}` chạy đường BGRA copy (không phải VideoProcessor NV12).", s(p, &["name"]).unwrap_or("?")));
    }
    // ---- tear test (host side: flat-colour pattern, every converted NV12 frame sampled top/middle/bottom)
    for p in &phases {
        let Some(checked) = num(p, &["tear", "checked"]) else { continue };
        let torn = num(p, &["tear", "torn"]).unwrap_or(0.0);
        let label = format!("{}/{}", s(p, &["name"]).unwrap_or("tear"), s(p, &["variant"]).unwrap_or("A"));
        let sync_on = p.get("gpu_sync").and_then(|g| g.get("enabled")).and_then(Value::as_bool).unwrap_or(false);
        let colors = num(p, &["tear", "distinct_colors"]).unwrap_or(0.0);
        if checked < 30.0 {
            add("info", "TEAR", format!("Phase `{label}`: chỉ kiểm {checked:.0} khung (mẫu thử không hiện trên màn hình được chụp, hoặc không đọc ngược được NV12)."));
        } else if colors < 2.0 {
            add("warn", "TEAR", format!("Phase `{label}`: chỉ thấy {colors:.0} màu -> cửa sổ mẫu thử không phủ màn hình được chụp; không kết luận được."));
        } else if torn == 0.0 {
            add("ok", "TEAR", format!("Phase `{label}` (đồng bộ GPU {}): 0/{checked:.0} khung bị xé trước khi mã hoá (capture/convert sạch).", if sync_on { "bật" } else { "tắt" }));
        } else if torn / checked > 0.9 {
            add("warn", "TEAR", format!("Phase `{label}`: {torn:.0}/{checked:.0} khung 'xé' - gần như mọi khung: nhiều khả năng mẫu thử không phủ kín màn hình (DPI/vị trí cửa sổ), không phải xé thật."));
        } else {
            add("warn", "TEAR", format!("Phase `{label}` (đồng bộ GPU {}): {torn:.0}/{checked:.0} khung bị xé ngay tại capture/convert (trước encoder). Ví dụ: {}", if sync_on { "bật" } else { "tắt" }, p["tear"]["examples"][0].as_str().unwrap_or("-")));
        }
        let (overruns, timeouts) = (num(p, &["gpu_sync", "slot_overruns"]).unwrap_or(0.0), num(p, &["gpu_sync", "timeouts"]).unwrap_or(0.0));
        if overruns > 0.0 {
            add("warn", "TEAR", format!("Phase `{label}`: {overruns:.0} lần phải ghi đè texture ring khi encoder còn giữ (encoder chậm hơn nhịp chụp) - nguồn xé còn lại."));
        }
        if timeouts > 0.0 {
            add("warn", "TEAR", format!("Phase `{label}`: {timeouts:.0} lần GPU không xong chuyển màu trong 20 ms (game chiếm GPU, game_priority?)."));
        }
    }
    // ---- self-healing (frozen block / reference corruption): drops, IDR traffic, intra-refresh cost
    for p in &phases {
        let label = format!("{}/{}", s(p, &["name"]).unwrap_or("?"), s(p, &["variant"]).unwrap_or("A"));
        let dropped = num(p, &["resilience", "encoded_frames_dropped"]).unwrap_or(0.0);
        if dropped > 0.0 {
            add("warn", "RESIL", format!("Phase `{label}`: {dropped:.0} khung mã hoá bị rớt (kênh video->phiên đầy). Mỗi lần host ép IDR và bỏ delta cho tới IDR; nếu lặp lại, đường gửi (USB/Wi-Fi) không theo kịp bitrate."));
        }
        let mism = num(p, &["resilience", "key_flag_mismatch"]).unwrap_or(0.0);
        if mism > 0.0 {
            add("warn", "RESIL", format!("Phase `{label}`: {mism:.0} lần encoder được ép IDR nhưng bitstream không có NAL IDR (driver bỏ qua ForcePictureType)."));
        }
        let (req, granted) = (num(p, &["resilience", "idr_requests_received"]).unwrap_or(0.0), num(p, &["resilience", "idr_granted"]).unwrap_or(0.0));
        if req >= 8.0 {
            add("warn", "RESIL", format!("Phase `{label}`: client xin IDR {req:.0} lần (cấp ngay {granted:.0}) trong một phase ngắn: có khung bị mất/lệch liên tục (xem log client `video-health`)."));
        }
    }
    if let (Some((base_kbps, base_label, mech)), Some(f)) = (
        resil_baseline_kbps(&phases),
        phases.iter().find(|p| s(p, &["name"]) == Some("gradient") && s(p, &["variant"]) == Some("F")),
    ) {
        if let Some(bf) = num(f, &["encode", "bitrate_kbps"]) {
            if bf > 0.0 {
                let pct = 100.0 * (base_kbps - bf) / bf;
                add("info", "RESIL", format!("Intra refresh ({mech}) có bitrate {base_label} = {base_kbps:.0} kbps so với gradient/F (tắt) = {bf:.0} kbps ({pct:+.1}%)."));
            }
        }
    }
    if let Some(bi) = max_of(&motion, &["encode", "bimodal_gt_1_5x_p50_pct"]) {
        if bi >= 5.0 {
            add("warn", "AMF-DRAIN", format!("Độ trễ encode có dấu hiệu hai đỉnh (bimodal): {bi:.1}% khung có submit→output > 1.5x p50. Kiểm tra luồng drain AMF (RV_AMF_DRAIN) và chế độ nguồn Windows."));
        }
    }
    {
        let fast = max_of(&motion, &["source", "presents_faster_than_refresh_pct"]).unwrap_or(0.0);
        if fast >= 20.0 {
            add("info", "TEAR", format!("{fast:.0}% lần DWM present cách nhau < 60% chu kỳ làm tươi: nguồn đang present nhanh hơn màn hình (game tắt VSync / cho phép tearing). Bật VSync trong game hoặc giới hạn FPS bằng tần số màn hình ảo để tránh khung gốc bị xé."));
        }
    }
    let fps_target = num_or_str(rep, &["static", "stream.fps"]).or_else(|| num_or_str(rep, &["static", "stream_fps"])).unwrap_or(60.0).max(1.0);
    if let Some(p99) = max_of(&motion, &["encode", "encode_ms", "p99"]) {
        let budget = 1000.0 / fps_target;
        if p99 > budget * 0.8 {
            add("warn", "-", format!("Encode p99={p99:.1} ms > 80% ngân sách khung ({budget:.1} ms @ {fps_target:.0} fps mục tiêu): encoder là nút thắt (nếu AMF pipeline đang bật, đây là độ trễ submit→xong, không phải thời gian chiếm engine)."));
        } else {
            add("ok", "-", format!("Encode p99={p99:.1} ms (ngân sách {budget:.1} ms): ổn."));
        }
    }
    // Frame rate actually sent vs the target, per motion phase.
    for p in &motion {
        if let Some(sent) = num(p, &["send", "fps_sent"]) {
            if sent < fps_target * 0.92 {
                add("warn", "AMF-PIPE", format!("Pha `{}`: gửi {sent:.0} fps < {fps_target:.0} fps mục tiêu (-{:.0}%).", s(p, &["name"]).unwrap_or("?"), 100.0 * (1.0 - sent / fps_target)));
            }
        }
    }
    // Static screen should cost (almost) nothing beyond the idle floor.
    if let Some(st) = phases.iter().find(|p| s(p, &["name"]) == Some("static") && s(p, &["variant"]).unwrap_or("A") == "A") {
        let floor = num_or_str(rep, &["static", "settings.idle_fps"]).unwrap_or(10.0);
        if let Some(sent) = num(st, &["send", "fps_sent"]) {
            let allowed = (floor * 1.5).max(15.0);
            if sent > allowed {
                let dirty = st.get("capture").and_then(|c| c.get("dirty"));
                let area = dirty.and_then(|d| num(d, &["area_pct_mean"]));
                let bbox = dirty.and_then(|d| d.get("bbox")).filter(|b| !b.is_null()).map(|b| b.to_string());
                let ptr = num(st, &["capture", "skipped_pointer_per_s"]).unwrap_or(0.0);
                add("warn", "STATIC", format!(
                    "Màn hình tĩnh nhưng host vẫn gửi {sent:.0} fps (sàn idle={floor:.0}): DXGI báo thay đổi pixel liên tục (diện tích đổi TB {}%, vùng {}; cập nhật chỉ-con-trỏ bị bỏ {ptr:.0}/s). Thường do cửa sổ/animation trên màn hình được chia sẻ (GUI RemoteView, thanh tiến trình, con trỏ nhấp nháy, đồng hồ).",
                    area.map_or("?".into(), |a| format!("{a:.3}")),
                    bbox.unwrap_or_else(|| "?".into()),
                ));
            } else {
                add("ok", "STATIC", format!("Màn hình tĩnh: host gửi {sent:.0} fps (sàn idle={floor:.0}): đúng kỳ vọng."));
            }
        }
    }
    // Power / LTPO trade-off of the idle floor.
    if let Some(floor) = num_or_str(rep, &["static", "settings.idle_fps"]).filter(|f| *f >= 30.0) {
        add("info", "LTPO", format!(
            "idle_fps={floor:.0} (>= 30): khi màn hình tĩnh host vẫn gửi >= {floor:.0} khung/giây nên Tab không thể hạ tần số quét dưới 120 Hz (LTPO chỉ hạ khi nguồn khung thưa); đặt 10-20 để tiết kiệm pin, giữ {floor:.0} để phản hồi gõ phím mượt hơn. Công cụ không đổi cài đặt của bạn."
        ));
    }
    if let Some(dp) = max_of(&motion, &["send", "drop_pct"]) {
        if dp > 1.0 {
            add("warn", "-", format!("Rớt {dp:.1}% khung (hàng đợi/gửi lỗi) trong pha chuyển động."));
        }
    }
    if let (Some(low1), Some(avg)) = (max_of(&motion, &["send", "fps_low1"]), max_of(&motion, &["send", "fps_avg"])) {
        if avg > 0.0 && low1 < avg * 0.6 {
            add("warn", "-", format!("1% low {low1:.0} fps << trung bình {avg:.0} fps: giật cục bộ (xem frame_ms_std)."));
        }
    }
    // Which stage made the late frames late (see `attribute_late`).
    for p in &motion {
        let (Some(late), Some(n)) = (num(p, &["late", "late"]), num(p, &["late", "intervals"])) else { continue };
        if n < 20.0 || late < 1.0 {
            continue;
        }
        let causes = p.get("late").and_then(|l| l.get("causes")).and_then(Value::as_object);
        let mut v: Vec<(&str, f64)> = causes.map(|m| m.iter().filter_map(|(k, c)| c.as_f64().map(|c| (k.as_str(), c))).collect()).unwrap_or_default();
        v.sort_by(|a, b| b.1.total_cmp(&a.1));
        let top: Vec<String> = v.iter().take(3).map(|(k, c)| format!("{k} {:.0}%", 100.0 * c / late)).collect();
        let verdict = v.first().map_or("", |(k, _)| cause_verdict(k));
        add("info", "STUTTER", format!(
            "Pha `{}`: {late:.0}/{n:.0} khoảng gửi trễ (> {:.1} ms, tệ nhất {:.0} ms). Nguyên nhân: {}. {verdict}",
            s(p, &["name"]).unwrap_or("?"),
            num(p, &["late", "threshold_ms"]).unwrap_or(0.0),
            num(p, &["late", "worst_ms"]).unwrap_or(0.0),
            top.join(", ")
        ));
    }
    if let Some(cpu) = motion.iter().filter_map(|p| num(p, &["system", "cpu_process_pct", "mean"])).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x)))) {
        if cpu > 25.0 {
            add("warn", "OPT-09", format!("CPU của RemoteView {cpu:.0}% tổng máy (>25%): xem lại mã hoá/AEAD/FEC."));
        }
    }

    // ---- LAN (OPT-03b / OPT-06 / OPT-07)
    let lan: Vec<&Value> = phases.iter().copied().filter(|p| p.get("links").and_then(|l| l.get("lan")).is_some_and(|x| !x.is_null())).collect();
    if !lan.is_empty() {
        if let Some(loss) = max_of(&lan, &["links", "lan", "loss_permille", "mean"]) {
            if loss > 10.0 {
                add("warn", "OPT-07", format!("Mất gói Wi-Fi trung bình {:.1}% (>1%): FEC/NACK/phản hồi nhanh hơn đáng cân nhắc (OPT-07).", loss / 10.0));
            } else {
                add("ok", "OPT-07", format!("Mất gói Wi-Fi {:.2}%: FEC hiện tại đủ.", loss / 10.0));
            }
        }
        if let Some(rtt) = max_of(&lan, &["links", "lan", "rtt_ms", "p95"]) {
            if rtt > 20.0 {
                add("warn", "OPT-03b", format!("RTT Wi-Fi p95={rtt:.1} ms (>20 ms): jitter cao; thử A/B DSCP (OPT-03b) + kiểm tra WMM/AP."));
            } else {
                add("ok", "OPT-03b", format!("RTT Wi-Fi p95={rtt:.1} ms: tốt; DSCP khác EF khó cải thiện thêm."));
            }
        }
        if let Some(rate) = lan.iter().filter_map(|p| num(p, &["links", "lan", "aimd_rate_pct", "mean"])).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.min(x)))) {
            if rate < 90.0 {
                add("warn", "-", format!("AIMD hạ bitrate xuống trung bình {rate:.0}% của mức chọn: đường Wi-Fi không chịu nổi bitrate đặt."));
            }
        }
        if let Some(pps) = max_of(&lan, &["links", "lan", "packets_per_s"]) {
            add("info", "OPT-06", format!("Wi-Fi gửi tối đa {pps:.0} gói/s (payload 1150 B): nếu CPU thấp, tăng payload/USO (OPT-06) lợi ích nhỏ."));
        }
        let errs: f64 = lan.iter().filter_map(|p| num(p, &["lan_udp", "send_errors"])).sum();
        let wb: f64 = lan.iter().filter_map(|p| num(p, &["lan_udp", "send_would_block"])).sum();
        if errs > 0.0 {
            add("warn", "OPT-06", format!("Lỗi gửi socket UDP: {errs:.0} (mạng/kích thước gói)."));
        }
        if wb > 0.0 {
            add("warn", "OPT-06", format!("Socket UDP đầy (WouldBlock) {wb:.0} lần: gói bị bỏ ở host; tăng SO_SNDBUF hoặc giảm burst."));
        }
    }
    match s(rep, &["static", "lan.dscp"]) {
        Some(d) if d.contains("set=false") => add("info", "OPT-03b", format!("DSCP: {d} - Windows không áp dụng IP_TOS nếu không có chính sách QoS; kết luận cần Wireshark.")),
        Some(d) => add("info", "OPT-03b", format!("DSCP: {d} (Windows có thể bỏ qua nếu không có chính sách QoS)")),
        None => {}
    }

    // ---- AMF read-back (OPT-02)
    if let Some(l) = s(rep, &["static", "amf.profile_level"]) {
        let tier = s(rep, &["static", "amf.tier"]).unwrap_or("?");
        if l == "186" {
            add("info", "OPT-02b", format!("AMF tự chọn profile level 6.2 (tier={tier}): cân nhắc chỉ nếu Android decoder bị ảnh hưởng (DPB); đổi level đụng giới hạn bitrate -> rủi ro."));
        } else {
            add("ok", "OPT-02b", format!("AMF profile_level={l} tier={tier}: không phải 6.2, bỏ OPT-02b."));
        }
    }
    if let Some(sk) = s(rep, &["static", "amf.rc_skip_frame"]) {
        if sk != "0" && sk != "?" {
            add("warn", "OPT-02a", format!("rc_skip_frame={sk}: AMF vẫn có thể bỏ khung!"));
        } else {
            add("ok", "OPT-02a", format!("rc_skip_frame={sk}: skip-frame đã tắt thật."));
        }
    }
    if let Some(t) = rep.get("host").and_then(|h| h.get("timer_resolution_in_effect")).and_then(|t| num(t, &["current_ms"])) {
        if t > 1.6 {
            add("warn", "-", format!("Độ phân giải timer hiệu lực {t:.2} ms (không phải ~1 ms): pacing 120 Hz sẽ lệch (kiểm tra PowerThrottling/timeBeginPeriod)."));
        } else {
            add("ok", "-", format!("Timer resolution hiệu lực {t:.2} ms."));
        }
    }

    // ---- A/B (OPT-01 / OPT-14)
    for b in phases.iter().filter(|p| s(p, &["variant"]).unwrap_or("A") != "A") {
        let name = s(b, &["name"]).unwrap_or("?");
        let Some(a) = phases.iter().find(|p| s(p, &["name"]) == Some(name) && s(p, &["variant"]).unwrap_or("A") == "A") else { continue };
        let ov = s(b, &["overrides"]).unwrap_or("");
        let d = |path: &[&str]| num(b, path).zip(num(a, path)).map(|(x, y)| x - y);
        let mut parts = Vec::new();
        for (label, path) in [
            ("encode p50 (ms, submit→output)", &["encode", "encode_ms", "p50"][..]),
            ("encode p95 (ms)", &["encode", "encode_ms", "p95"][..]),
            ("3D own %", &["system", "gpu_engine_own", "3D", "mean"][..]),
            ("Copy own %", &["system", "gpu_engine_own", "Copy", "mean"][..]),
            ("CPU process %", &["system", "cpu_process_pct", "mean"][..]),
            ("bitrate kbps", &["encode", "bitrate_kbps"][..]),
            ("fps 1% low", &["send", "fps_low1"][..]),
            ("fps gửi", &["send", "fps_sent"][..]),
        ] {
            if let Some(x) = d(path) {
                parts.push(format!("{label} {x:+.2}"));
            }
        }
        if let Some(x) = gpu_mean(b, "gpu_engine_own", ENG_VIDEO_PROC).zip(gpu_mean(a, "gpu_engine_own", ENG_VIDEO_PROC)).map(|(x, y)| x - y) {
            parts.push(format!("Video Processing own % {x:+.2}"));
        }
        if let Some(x) = gpu_mean(b, "gpu_engine_own", ENG_VIDEO_ENC).zip(gpu_mean(a, "gpu_engine_own", ENG_VIDEO_ENC)).map(|(x, y)| x - y) {
            parts.push(format!("Video Codec own % {x:+.2}"));
        }
        let item = if ov.contains("amf_drain") {
            "AMF-DRAIN"
        } else if ov.contains("amf_depth") {
            "AMF-DEPTH"
        } else if ov.contains("amf_input") {
            "OPT-01"
        } else if ov.contains("amf_pipeline") {
            "AMF-PIPE"
        } else {
            "OPT-14"
        };
        add("info", item, format!("A/B `{name}` [{ov}] so với baseline: {}", if parts.is_empty() { "không có số liệu".into() } else { parts.join(", ") }));
    }

    // ---- AMF pipeline depth comparison (same pattern, only the pipeline setting differs)
    for name in ["gradient", "game"] {
        let mut rows: Vec<(String, &Value)> = Vec::new();
        for p in phases.iter().filter(|p| s(p, &["name"]) == Some(name)) {
            let ov = s(p, &["overrides"]).unwrap_or("");
            if ov.contains("amf_input") || ov.contains("game_priority") {
                continue;
            }
            let Some(note) = s(p, &["notes", "amf.pipeline"]) else { continue };
            let label = if note.starts_with("synchronous") {
                "đồng bộ".to_string()
            } else {
                format!("pipeline{}", amf_depth_suffix(Some(note)))
            };
            if !rows.iter().any(|r| r.0 == label) {
                rows.push((label, p));
            }
        }
        if rows.len() >= 2 {
            let parts: Vec<String> = rows
                .iter()
                .map(|(l, p)| {
                    format!(
                        "{l}: gửi {} fps, 1% low {}, submit→output p50/p95 {}/{} ms",
                        f(p, &["send", "fps_sent"]),
                        f(p, &["send", "fps_low1"]),
                        f(p, &["encode", "encode_ms", "p50"]),
                        f(p, &["encode", "encode_ms", "p95"])
                    )
                })
                .collect();
            add("info", "AMF-DEPTH", format!("So sánh độ sâu AMF pha `{name}`: {}.", parts.join(" | ")));
        }
    }

    // ---- Android
    if let Some(aps) = rep.get("android").and_then(|a| a.get("phases")).and_then(Value::as_array) {
        let amot: Vec<&Value> = aps.iter().filter(|p| num(p, &["idx"]).is_some_and(|i| i >= 1.0)).collect();
        if let Some(d) = amot.iter().filter_map(|p| num(p, &["decode_ms", "p95"])).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x)))) {
            if d > 8.0 {
                add("warn", "OPT-04", format!("Decode p95={d:.1} ms trên Android (>8 ms): decoder/tier cần xem lại."));
            } else {
                add("ok", "OPT-04", format!("Decode p95={d:.1} ms trên Android: tốt."));
            }
        }
        if let Some(t) = aps.iter().filter_map(|p| num(p, &["thermal", "status"])).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x)))) {
            if t >= 2.0 {
                add("warn", "OPT-10", format!("Android thermal status={t:.0} (>= moderate): thiết bị bị throttling trong lúc đo."));
            }
        }
        if let Some(pw) = aps.iter().filter_map(|p| num(p, &["battery", "power_mw_mean"])).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x)))) {
            if pw > 0.0 {
                add("info", "OPT-10", format!("Công suất pin Android cao nhất ~{pw:.0} mW (đọc BATTERY_PROPERTY_CURRENT_NOW; nhiễu khi đang sạc): dùng so sánh static vs motion để quyết setPreferPowerEfficiency."));
            }
        }
        if let (Some(st), Some(mo)) = (
            aps.iter().find(|p| num(p, &["idx"]) == Some(0.0)).and_then(|p| num(p, &["display_hz"])),
            amot.iter().filter_map(|p| num(p, &["display_hz"])).fold(None::<f64>, |a, x| Some(a.map_or(x, |y| y.max(x)))),
        ) {
            if mo > 0.0 && (st - mo).abs() < 1.0 {
                add("info", "OPT-13b", format!("Màn hình giữ {st:.0} Hz cả lúc tĩnh lẫn chuyển động (không hạ LTPO khi tĩnh): ARR/bỏ ghim mode có thể tiết kiệm pin."));
            } else if mo > 0.0 {
                add("ok", "OPT-13b", format!("Màn hình hạ tần số khi tĩnh ({st:.0} Hz) so với chuyển động ({mo:.0} Hz): LTPO đang làm việc."));
            }
        }
    }
    if let Some(w) = rep.get("android").and_then(|a| a.get("wifi")).filter(|w| !w.is_null()) {
        if let Some(ls) = num(w, &["link_mbps"]) {
            if ls > 0.0 && ls < 400.0 {
                add("warn", "OPT-06", format!("Wi-Fi link speed Android chỉ {ls:.0} Mbps ({}): thấp cho stream bitrate cao.", s(w, &["standard"]).unwrap_or("?")));
            }
        }
        if let Some(r) = num(w, &["rssi"]) {
            if r < -65.0 {
                add("warn", "OPT-03b", format!("RSSI Wi-Fi {r:.0} dBm (yếu < -65): đứng gần AP/dùng 5-6 GHz."));
            }
        }
    }
    if rep.get("android").is_none_or(Value::is_null) {
        add("info", "-", "Không nhận được số liệu từ Android (APK cũ chưa hỗ trợ bench, hoặc chưa kết nối).".into());
    }
    out
}

// ------------------------------------------------------------------ markdown

fn f(v: &Value, path: &[&str]) -> String {
    num(v, path).map_or("-".into(), |x| if x.abs() >= 100.0 { format!("{x:.0}") } else { format!("{x:.2}") })
}

fn md_table(out: &mut String, header: &[String], rows: &[(String, Vec<String>)]) {
    out.push_str(&format!("| Chỉ số | {} |\n", header.join(" | ")));
    out.push_str(&format!("|---|{}|\n", header.iter().map(|_| "---").collect::<Vec<_>>().join("|")));
    for (label, cells) in rows {
        out.push_str(&format!("| {label} | {} |\n", cells.join(" | ")));
    }
    out.push('\n');
}

/// "Why were frames sent late" tables: interval histogram, culprit counts, per-stage timing.
fn late_markdown(o: &mut String, phases: &[&Value], hdr: &[String]) {
    if !phases.iter().any(|p| p.get("late").is_some_and(|l| !l.is_null())) {
        return;
    }
    o.push_str("### Khung gửi trễ: nguyên nhân (khoảng cách gửi > 1.5x mục tiêu)\n\n");
    o.push_str("Mỗi khoảng cách gửi quá dài được quy cho công đoạn chậm nhất (so với trung vị của chính công đoạn đó trong phase) trong khoảng ngay trước khung. `idle_floor_repeat` = nhịp sàn idle_fps (không phải giật).\n\n");
    let mut causes: Vec<String> = Vec::new();
    for st in STAGES {
        causes.push(st.key().to_string());
    }
    causes.push(CAUSE_IDLE_REPEAT.to_string());
    causes.push(CAUSE_UNEXPLAINED.to_string());
    let mut rows: Vec<(String, Vec<String>)> = vec![
        ("Ngưỡng trễ (ms)".into(), phases.iter().map(|p| f(p, &["late", "threshold_ms"])).collect()),
        ("Khoảng cách gửi đo được".into(), phases.iter().map(|p| f(p, &["late", "intervals"])).collect()),
        ("Số khoảng cách trễ".into(), phases.iter().map(|p| f(p, &["late", "late"])).collect()),
        ("Trễ (% khoảng cách)".into(), phases.iter().map(|p| f(p, &["late", "late_pct"])).collect()),
        ("Khoảng cách tệ nhất (ms)".into(), phases.iter().map(|p| f(p, &["late", "worst_ms"])).collect()),
        ("Khoảng > 500 ms (keepalive, bỏ qua)".into(), phases.iter().map(|p| f(p, &["late", "idle_gaps_over_500ms"])).collect()),
        ("Khung gửi lại (idle repeat)".into(), phases.iter().map(|p| f(p, &["late", "repeat_frames"])).collect()),
    ];
    for c in &causes {
        let label = STAGES.iter().find(|s| s.key() == c).map_or(c.clone(), |s| format!("{} ({})", s.key(), s.label()));
        rows.push((format!("Trễ do: {label}"), phases.iter().map(|p| num(p, &["late", "causes", c]).map_or("0".into(), |x| format!("{x:.0}"))).collect()));
    }
    md_table(o, hdr, &rows);
    o.push_str("### Histogram khoảng cách gửi (% khung)\n\n");
    let nb = HIST_EDGES_MS.len() + 1;
    let rows: Vec<(String, Vec<String>)> = (0..nb)
        .map(|i| {
            (
                hist_label(i),
                phases
                    .iter()
                    .map(|p| p.get("late").and_then(|l| l.get("interval_hist")).and_then(Value::as_array).and_then(|a| a.get(i)).and_then(|b| num(b, &["pct"])).map_or("-".into(), |x| format!("{x:.1}")))
                    .collect(),
            )
        })
        .collect();
    md_table(o, hdr, &rows);
    o.push_str("### Thời gian từng công đoạn (ms, p50 / p99)\n\n");
    let rows: Vec<(String, Vec<String>)> = STAGES
        .iter()
        .map(|st| {
            (
                format!("{} ({})", st.key(), st.label()),
                phases.iter().map(|p| format!("{} / {}", f(p, &["late", "stage_ms", st.key(), "p50"]), f(p, &["late", "stage_ms", st.key(), "p99"]))).collect(),
            )
        })
        .collect();
    md_table(o, hdr, &rows);
}

/// `pipelined (depth 3, ...)` -> ` depth 3`.
fn amf_depth_suffix(note: Option<&str>) -> String {
    note.and_then(|n| n.split("depth ").nth(1)).and_then(|r| r.split([',', ')']).next()).map(|d| format!(" depth {}", d.trim())).unwrap_or_default()
}

/// Renders the report (JSON from [`build_report`]) as Markdown.
pub fn to_markdown(rep: &Value) -> String {
    let mut o = String::new();
    o.push_str(&format!("# RemoteView benchmark {}\n\n", s(rep, &["id"]).unwrap_or("")));
    o.push_str(&format!(
        "- Bắt đầu: {}  |  thời lượng: {} s{}\n- Host: build `{}`, {}, {} CPU logic\n- Timer resolution hiệu lực: {} ms (lúc bắt đầu {} ms)\n- Chế độ nguồn Windows: {}  |  Nguồn điện: {}\n\n",
        s(rep, &["started"]).unwrap_or("?"),
        f(rep, &["duration_s"]),
        if rep.get("cancelled").and_then(Value::as_bool) == Some(true) { "  (ĐÃ HUỶ - số liệu một phần)" } else { "" },
        s(rep, &["host", "build"]).unwrap_or("?"),
        s(rep, &["host", "os"]).unwrap_or("?"),
        f(rep, &["host", "logical_cpus"]),
        f(rep, &["host", "timer_resolution_in_effect", "current_ms"]),
        f(rep, &["host", "timer_resolution_at_start", "current_ms"]),
        s(rep, &["host", "power", "mode_summary"]).unwrap_or("-"),
        s(rep, &["host", "power", "source_summary"]).unwrap_or("-"),
    ));
    if let Some(h) = rep.get("hints").and_then(Value::as_array) {
        o.push_str("## Gợi ý quyết định\n\n");
        for x in h {
            let tag = match s(x, &["level"]) {
                Some("warn") => "CẢNH BÁO",
                Some("ok") => "OK",
                _ => "INFO",
            };
            o.push_str(&format!("- **{tag}** [{}] {}\n", s(x, &["item"]).unwrap_or("-"), s(x, &["text"]).unwrap_or("")));
        }
        o.push('\n');
    }
    if let Some(st) = rep.get("static").and_then(Value::as_object) {
        o.push_str("## Cấu hình thực tế (đọc ngược)\n\n");
        for (k, v) in st {
            o.push_str(&format!("- `{k}` = {}\n", v.as_str().unwrap_or("")));
        }
        o.push('\n');
    }
    let phases: Vec<&Value> = rep.get("phases").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    if !phases.is_empty() {
        o.push_str("## Host theo phase\n\n");
        let hdr: Vec<String> = phases.iter().map(|p| format!("{}/{}", s(p, &["name"]).unwrap_or("?"), s(p, &["variant"]).unwrap_or("A"))).collect();
        let row = |label: &str, path: &[&str]| (label.to_string(), phases.iter().map(|p| f(p, path)).collect::<Vec<_>>());
        let rows = vec![
            ("Thời lượng (s)".to_string(), phases.iter().map(|p| f(p, &["secs"])).collect()),
            ("Đường capture".to_string(), phases.iter().map(|p| s(p, &["capture", "path"]).unwrap_or("-").to_string()).collect()),
            ("AMF input (đọc ngược)".to_string(), phases.iter().map(|p| s(p, &["notes", "amf.input_path"]).unwrap_or("-").to_string()).collect()),
            ("AMF pipeline (đọc ngược, từng phase)".to_string(), phases.iter().map(|p| s(p, &["notes", "amf.pipeline"]).map(|x| x.split(" (").next().unwrap_or(x).to_string() + &amf_depth_suffix(s(p, &["notes", "amf.pipeline"]))).unwrap_or_else(|| "-".into())).collect()),
            ("Override A/B".to_string(), phases.iter().map(|p| s(p, &["overrides"]).filter(|x| !x.is_empty()).unwrap_or("-").to_string()).collect()),
            row("Capture CPU ms p50", &["capture", "capture_ms", "p50"]),
            row("Capture CPU ms p95", &["capture", "capture_ms", "p95"]),
            row("Convert (submit) ms p50", &["capture", "convert_ms", "p50"]),
            row("Convert (submit) ms p95", &["capture", "convert_ms", "p95"]),
            row("DXGI cập nhật chỉ-con-trỏ bị bỏ /s", &["capture", "skipped_pointer_per_s"]),
            row("DXGI present không đổi pixel bị bỏ /s", &["capture", "skipped_noop_per_s"]),
            row("DXGI khung có vùng đổi /s", &["capture", "dirty", "frames_per_s"]),
            row("Diện tích đổi TB (% màn hình)", &["capture", "dirty", "area_pct_mean"]),
            row("Khung đổi < 0.1% màn hình (%)", &["capture", "dirty", "tiny_pct"]),
            ("Vùng đổi (bbox l,t,r,b)".to_string(), phases.iter().map(|p| p.get("capture").and_then(|c| c.get("dirty")).and_then(|d| d.get("bbox")).filter(|b| !b.is_null()).map(|b| b.to_string()).unwrap_or_else(|| "-".into())).collect()),
            row("Encode ms p50", &["encode", "encode_ms", "p50"]),
            row("Encode ms p95", &["encode", "encode_ms", "p95"]),
            row("Encode ms p99", &["encode", "encode_ms", "p99"]),
            row("Encode > 1.5x p50 (%, bimodal)", &["encode", "bimodal_gt_1_5x_p50_pct"]),
            row("VCN xong → engine nhận ms p50", &["encode", "vcn_to_engine_ms", "p50"]),
            row("VCN xong → engine nhận ms p95", &["encode", "vcn_to_engine_ms", "p95"]),
            row("Bitrate kbps", &["encode", "bitrate_kbps"]),
            row("Khung delta KB (mean)", &["encode", "delta_kb", "mean"]),
            row("Số IDR", &["encode", "idr_count"]),
            row("IDR KB (p50)", &["encode", "idr_kb", "p50"]),
            row("IDR KB (max)", &["encode", "idr_kb", "max"]),
            row("FPS gửi", &["send", "fps_sent"]),
            row("FPS trung bình", &["send", "fps_avg"]),
            row("FPS 1% low", &["send", "fps_low1"]),
            row("Frame ms std", &["send", "frame_ms_std"]),
            row("Frame ms variance", &["send", "frame_ms_var"]),
            row("Rớt hàng đợi + lỗi gửi (%)", &["send", "drop_pct"]),
            ("Tự phục hồi (cơ chế)".to_string(), phases.iter().map(|p| s(p, &["resilience", "mechanism"]).unwrap_or("-").to_string()).collect()),
            row("IDR yêu cầu nhận (client -> host)", &["resilience", "idr_requests_received"]),
            row("IDR được cấp", &["resilience", "idr_granted"]),
            row("IDR bị gộp (hoãn rồi cấp sau)", &["resilience", "idr_coalesced"]),
            row("Khung mã hoá bị rớt (host, kênh đầy)", &["resilience", "encoded_frames_dropped"]),
            row("Khung delta bỏ khi chờ IDR", &["resilience", "deltas_discarded_waiting_key"]),
            row("Lỗi gửi khung", &["resilience", "send_failures"]),
            row("IDR định kỳ (dự phòng)", &["resilience", "periodic_idr"]),
            row("Cờ key sai (NAL thật khác yêu cầu)", &["resilience", "key_flag_mismatch"]),
            row("Encoder từ chối khung (đầy/kẹt), đã nộp lại", &["resilience", "encoder_input_skipped_retried"]),
            row("CPU process % (mean)", &["system", "cpu_process_pct", "mean"]),
            row("CPU hệ thống % (mean)", &["system", "cpu_system_pct", "mean"]),
            row("RAM dùng MB", &["system", "ram_used_mb", "mean"]),
            row("RAM process MB", &["system", "process_working_set_mb", "mean"]),
        ];
        md_table(&mut o, &hdr, &rows);
        late_markdown(&mut o, &phases, &hdr);
        // GPU engines: union of engine types.
        for (title, key) in [("GPU engine - riêng RemoteView (% mean / max)", "gpu_engine_own"), ("GPU engine - tổng toàn máy (% mean / max)", "gpu_engine_total")] {
            let mut types: Vec<String> = Vec::new();
            for p in &phases {
                if let Some(m) = p.get("system").and_then(|s| s.get(key)).and_then(Value::as_object) {
                    for k in m.keys() {
                        if !types.contains(k) {
                            types.push(k.clone());
                        }
                    }
                }
            }
            if types.is_empty() {
                continue;
            }
            o.push_str(&format!("### {title}\n\n"));
            let rows: Vec<(String, Vec<String>)> = types
                .iter()
                .map(|t| (t.clone(), phases.iter().map(|p| format!("{} / {}", f(p, &["system", key, t, "mean"]), f(p, &["system", key, t, "max"]))).collect()))
                .collect();
            md_table(&mut o, &hdr, &rows);
        }
        if let Some(v) = phases.last().and_then(|p| p.get("system")).and_then(|s| s.get("vram")).and_then(Value::as_array) {
            if !v.is_empty() {
                o.push_str("### VRAM (DXGI QueryVideoMemoryInfo, phase cuối)\n\n");
                for a in v {
                    o.push_str(&format!("- {}: {} / {} MB\n", s(a, &["adapter"]).unwrap_or("?"), f(a, &["used_mb"]), f(a, &["budget_mb"])));
                }
                o.push('\n');
            }
        }
        for link in ["usb", "lan"] {
            if !phases.iter().any(|p| p.get("links").and_then(|l| l.get(link)).is_some_and(|x| !x.is_null())) {
                continue;
            }
            o.push_str(&format!("## Liên kết {}\n\n", link.to_uppercase()));
            let row = |label: &str, path: &[&str]| (label.to_string(), phases.iter().map(|p| f(p, path)).collect::<Vec<_>>());
            let mut rows = vec![
                row("RTT ms p50", &["links", link, "rtt_ms", "p50"]),
                row("RTT ms p95", &["links", link, "rtt_ms", "p95"]),
                row("Decode ms (client báo) p95", &["links", link, "decode_ms_client", "p95"]),
                row("Gói/s", &["links", link, "packets_per_s"]),
                row("Mbps gửi", &["links", link, "mbps_out"]),
            ];
            if link == "usb" {
                rows.push(("Tốc độ liên kết".into(), phases.iter().map(|p| s(p, &["links", "usb", "usb", "link_speed"]).unwrap_or("-").to_string()).collect()));
                rows.push(row("bulk OUT wMaxPacketSize", &["links", "usb", "usb", "bulk_out_max_packet"]));
                rows.push(row("Thông lượng USB Mbps", &["links", "usb", "usb", "throughput_mbps"]));
                rows.push(row("Ghi bulk ms mean", &["links", "usb", "usb", "write_ms_mean"]));
                rows.push(row("Ghi bulk ms p50", &["links", "usb", "usb", "write_ms_p50"]));
                rows.push(row("Ghi bulk ms p95", &["links", "usb", "usb", "write_ms_p95"]));
                rows.push(row("Ghi bulk ms p99", &["links", "usb", "usb", "write_ms_p99"]));
                rows.push(row("Lỗi ghi", &["links", "usb", "usb", "write_errors"]));
            } else {
                rows.push(row("Mất gói (‰) mean", &["links", "lan", "loss_permille", "mean"]));
                rows.push(row("AIMD rate % mean", &["links", "lan", "aimd_rate_pct", "mean"]));
                rows.push(row("FEC floor mean", &["links", "lan", "fec_floor", "mean"]));
                rows.push(row("Socket gửi lỗi", &["lan_udp", "send_errors"]));
                rows.push(row("Socket đầy (WouldBlock)", &["lan_udp", "send_would_block"]));
            }
            md_table(&mut o, &hdr, &rows);
        }
    }
    if let Some(a) = rep.get("android").filter(|a| !a.is_null()) {
        o.push_str("## Android\n\n");
        o.push_str(&format!(
            "- Thiết bị: {} (SDK {})\n- Decoder: `{}` tier `{}` keys [{}]\n- Màn hình: mode {} , hỗ trợ {} Hz\n- ADPF: {}\n",
            s(a, &["device", "model"]).unwrap_or("?"),
            f(a, &["device", "sdk"]),
            s(a, &["decoder", "name"]).unwrap_or("?"),
            s(a, &["decoder", "tier"]).unwrap_or("?"),
            a.get("decoder").and_then(|d| d.get("applied")).and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default(),
            s(a, &["display", "mode"]).unwrap_or("?"),
            a.get("display").and_then(|d| d.get("supported_hz")).map(|v| v.to_string()).unwrap_or_default(),
            a.get("adpf").map(|v| v.to_string()).unwrap_or_default(),
        ));
        if let Some(w) = a.get("wifi").filter(|w| !w.is_null()) {
            o.push_str(&format!("- Wi-Fi: link {} Mbps (rx {} / tx {}), RSSI {} dBm, chuẩn {}, {} MHz\n", f(w, &["link_mbps"]), f(w, &["rx_mbps"]), f(w, &["tx_mbps"]), f(w, &["rssi"]), s(w, &["standard"]).unwrap_or("?"), f(w, &["freq_mhz"])));
        }
        o.push('\n');
        if let Some(aps) = a.get("phases").and_then(Value::as_array) {
            let hdr: Vec<String> = aps.iter().map(|p| android_phase_label(rep, p)).collect();
            let row = |label: &str, path: &[&str]| (label.to_string(), aps.iter().map(|p| f(p, path)).collect::<Vec<_>>());
            let rows = vec![
                row("Thời lượng (s)", &["secs"]),
                row("Decode ms p50", &["decode_ms", "p50"]),
                row("Decode ms p95", &["decode_ms", "p95"]),
                row("Decode ms p99", &["decode_ms", "p99"]),
                row("Present ms p50", &["present_ms", "p50"]),
                row("Present ms p95", &["present_ms", "p95"]),
                row("Present ms p99", &["present_ms", "p99"]),
                row("Khung trình chiếu", &["presented"]),
                row("Khung bị bỏ (stale)", &["dropped"]),
                row("Tần số quét (Hz)", &["display_hz"]),
                row("Thermal status", &["thermal", "status"]),
                row("Thermal headroom", &["thermal", "headroom"]),
                row("Pin dòng TB (mA)", &["battery", "current_ma_mean"]),
                row("Pin công suất TB (mW)", &["battery", "power_mw_mean"]),
                row("CPU app %", &["app_cpu_pct"]),
                row("RTT ms (client)", &["rtt_ms"]),
                row("Mất gói % (client)", &["loss_pct"]),
            ];
            md_table(&mut o, &hdr, &rows);
        }
    }
    o
}

// ------------------------------------------------------------------ run control

pub fn bench_dir() -> PathBuf {
    crate::logfile::logs_dir().parent().map(|p| p.join("bench")).unwrap_or_else(|| PathBuf::from("bench"))
}

/// Newest `count` report files (`bench-*.md` / `.json`) for the "Xuất log" zip, oldest first.
pub fn recent_reports(dir: &std::path::Path, count: usize) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("bench-") && (n.ends_with(".md") || n.ends_with(".json")))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    let skip = v.len().saturating_sub(count * 2);
    v.split_off(skip)
}

fn emit(v: Value) {
    if crate::control::json_mode() {
        crate::control::emit(&v);
    }
}

fn event(state: &str, extra: Value) -> Value {
    let mut v = json!({"event": "bench", "state": state});
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, x) in e {
            o.insert(k.clone(), x.clone());
        }
    }
    v
}

fn queue_android(action: u8, phase: u8, secs: u16) {
    lock(&OUTBOX).push((action, phase, secs));
}

fn sampler_thread(id: String) {
    let _ = std::thread::Builder::new().name("rv-bench-sampler".into()).spawn(move || {
        let mut s = Sampler::new();
        let mut next = Instant::now() + Duration::from_millis(1000);
        loop {
            while Instant::now() < next {
                std::thread::sleep(Duration::from_millis(50));
                if !still_running(&id) {
                    return;
                }
            }
            next += Duration::from_millis(1000);
            let sample = s.sample();
            if let Some(run) = lock(&RUN).as_mut().filter(|r| r.id == id) {
                if let Some(p) = run.phases.last_mut().filter(|p| p.end.is_none()) {
                    add_sys(p, &sample);
                }
            } else {
                return;
            }
        }
    });
}

fn still_running(id: &str) -> bool {
    active() && lock(&RUN).as_ref().is_some_and(|r| r.id == id)
}

fn close_phase(run: &mut Run) {
    if let Some(p) = run.phases.last_mut().filter(|p| p.end.is_none()) {
        p.end = Some(Instant::now());
        p.sync1 = Some(crate::gpu_sync::counters());
        p.health1 = Some(crate::health::counters());
        p.notes = lock(&NOTES).clone();
        // The last tick of the phase is the baseline of the next one.
    }
}

/// Handles one GUI command. `rect` = captured desktop rectangle (for the test-pattern window).
pub fn handle(cmd: BenchCmd, rect: [i32; 4], link_hint: &str) {
    match cmd {
        BenchCmd::Start => start(rect, link_hint),
        BenchCmd::Phase { name, variant, amf_input, game_priority, amf_pipeline, amf_depth, gpu_sync, intra_refresh, amf_drain } => {
            phase(&name, &variant, amf_input.as_deref(), game_priority, amf_pipeline, amf_depth, gpu_sync, intra_refresh, amf_drain)
        }
        BenchCmd::Stop => stop(false),
        BenchCmd::Cancel => stop(true),
    }
}

fn start(rect: [i32; 4], link_hint: &str) {
    if active() {
        emit(event("error", json!({"message": "benchmark đang chạy"})));
        return;
    }
    let now = crate::logfile::now();
    let id = now.file_stamp();
    *lock(&ANDROID_JSON) = None;
    ANDROID_SENT.store(0, Ordering::SeqCst);
    lock(&OUTBOX).clear();
    let timer = crate::bench_sys::timer_resolution();
    let power = crate::bench_sys::power_info();
    *lock(&RUN) = Some(Run {
        id: id.clone(),
        started_wall: now.line_stamp(),
        started: Instant::now(),
        rect,
        phases: Vec::new(),
        last_ticks: BTreeMap::new(),
        timer,
        timer_before: timer,
        power,
        android_expected: true,
    });
    ACTIVE.store(true, Ordering::SeqCst);
    queue_android(rv_proto::bench_action::START, 0, 0);
    sampler_thread(id.clone());
    crate::control::log(crate::control::Level::Info, &format!("bench: bắt đầu {id} (link={link_hint}, rect={rect:?})"));
    emit(event("started", json!({"id": id, "rect": rect})));
}

#[allow(clippy::too_many_arguments)]
fn phase(name: &str, variant: &str, amf_input: Option<&str>, game_priority: Option<bool>, amf_pipeline: Option<bool>, amf_depth: Option<u8>, gpu_sync: Option<bool>, intra_refresh: Option<u32>, amf_drain: Option<bool>) {
    if !active() {
        emit(event("error", json!({"message": "phase: benchmark chưa bắt đầu"})));
        return;
    }
    let mut overrides = Vec::new();
    let new_amf = match amf_input {
        Some("bgra") => 2u8,
        Some("nv12") => 1,
        _ => 0,
    };
    let new_gp = match game_priority {
        Some(true) => 1u8,
        Some(false) => 2,
        None => 0,
    };
    if new_amf != 0 {
        overrides.push(format!("amf_input={}", amf_input.unwrap_or("")));
    }
    if let Some(g) = game_priority {
        overrides.push(format!("game_priority={}", if g { "on" } else { "off" }));
    }
    if let Some(p) = amf_pipeline {
        overrides.push(format!("amf_pipeline={}", if p { "on" } else { "off" }));
    }
    if let Some(d) = amf_depth {
        overrides.push(format!("amf_depth={d}"));
    }
    if let Some(g) = gpu_sync {
        overrides.push(format!("gpu_sync={}", if g { "on" } else { "off" }));
    }
    if let Some(n) = intra_refresh {
        overrides.push(format!("intra_refresh={}", if n == 0 { "off".to_string() } else { format!("{n}f") }));
    }
    if let Some(d) = amf_drain {
        overrides.push(format!("amf_drain={}", if d { "on" } else { "old" }));
    }
    INTRA_REFRESH_OVERRIDE.store(match intra_refresh { None => 0, Some(0) => 1, Some(n) => n.max(8) }, Ordering::SeqCst);
    AMF_DEPTH_OVERRIDE.store(amf_depth.unwrap_or(0), Ordering::SeqCst);
    AMF_INPUT_OVERRIDE.store(new_amf, Ordering::SeqCst);
    GAME_PRIORITY_OVERRIDE.store(new_gp, Ordering::SeqCst);
    AMF_PIPELINE_OVERRIDE.store(match amf_pipeline { Some(true) => 1, Some(false) => 2, None => 0 }, Ordering::SeqCst);
    AMF_DRAIN_OVERRIDE.store(match amf_drain { Some(true) => 1, Some(false) => 2, None => 0 }, Ordering::SeqCst);
    let idx;
    {
        let mut g = lock(&RUN);
        let Some(run) = g.as_mut() else { return };
        close_phase(run);
        // After the previous phase was closed: the new phase's GPU-sync A/B override and tear sampling.
        crate::gpu_sync::set_sync_override(gpu_sync);
        TEAR_ACTIVE.store(name.to_ascii_lowercase().starts_with("tear"), Ordering::SeqCst);
        idx = run.phases.len();
        let prev_ov = run.phases.last().map(|p| p.overrides.clone()).unwrap_or_default();
        let ov = overrides.join(",");
        if prev_ov != ov {
            REBUILD.store(true, Ordering::SeqCst);
        }
        let baseline = run.last_ticks.clone();
        run.phases.push(Phase::new(name, variant, ov, Instant::now(), &baseline));
        run.timer = crate::bench_sys::timer_resolution();
    }
    queue_android(rv_proto::bench_action::PHASE, idx as u8, 0);
    crate::control::log(crate::control::Level::Info, &format!("bench: phase #{idx} {name}/{variant} {}", overrides.join(",")));
    emit(event("phase", json!({"index": idx, "name": name, "variant": variant})));
}

fn stop(cancel: bool) {
    if !active() {
        if cancel {
            reset_overrides();
        }
        return;
    }
    let (android_expected, last_idx) = {
        let mut g = lock(&RUN);
        let Some(run) = g.as_mut() else { return };
        close_phase(run);
        (run.android_expected, run.phases.len().saturating_sub(1))
    };
    ACTIVE.store(false, Ordering::SeqCst);
    // Any override left on by the last phase (input path, GPU priority, AMF pipeline on/off, depth) must be undone
    // by a rebuild, or the user's stream keeps the A/B encoder (e.g. synchronous AMF) after the benchmark.
    let rebuild = [&AMF_INPUT_OVERRIDE, &GAME_PRIORITY_OVERRIDE, &AMF_PIPELINE_OVERRIDE, &AMF_DEPTH_OVERRIDE, &AMF_DRAIN_OVERRIDE]
        .iter()
        .any(|a| a.load(Ordering::SeqCst) != 0)
        || INTRA_REFRESH_OVERRIDE.load(Ordering::SeqCst) != 0;
    reset_overrides();
    if rebuild {
        REBUILD.store(true, Ordering::SeqCst); // back to the user's settings
    }
    queue_android(if cancel { rv_proto::bench_action::CANCEL } else { rv_proto::bench_action::STOP }, last_idx as u8, 0);
    if cancel {
        *lock(&RUN) = None;
        crate::control::log(crate::control::Level::Info, "bench: đã huỷ, trả lại cài đặt người dùng");
        emit(event("cancelled", json!({})));
        return;
    }
    emit(event("finalizing", json!({})));
    let _ = std::thread::Builder::new().name("rv-bench-final".into()).spawn(move || {
        let t0 = Instant::now();
        // Wait for the Android results only if a client actually received the command.
        while android_expected && t0.elapsed() < ANDROID_WAIT {
            if lock(&ANDROID_JSON).is_some() {
                break;
            }
            if ANDROID_SENT.load(Ordering::SeqCst) == 0 && t0.elapsed() > Duration::from_millis(1500) {
                break; // nobody got it (old client / not connected)
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let android = lock(&ANDROID_JSON).take().and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let Some(run) = lock(&RUN).take() else { return };
        let rep = build_report(&run, android, false);
        let md = to_markdown(&rep);
        let (jp, mp) = write_report(&run.id, &rep, &md);
        crate::control::log(crate::control::Level::Info, &format!("bench: xong, báo cáo {}", mp.display()));
        emit(event("done", json!({"id": run.id, "json_path": jp.display().to_string(), "md_path": mp.display().to_string(), "report": rep})));
    });
}

fn write_report(id: &str, rep: &Value, md: &str) -> (PathBuf, PathBuf) {
    let dir = bench_dir();
    let _ = std::fs::create_dir_all(&dir);
    let jp = dir.join(format!("bench-{id}.json"));
    let mp = dir.join(format!("bench-{id}.md"));
    let _ = std::fs::write(&jp, serde_json::to_vec_pretty(rep).unwrap_or_default());
    let _ = std::fs::write(&mp, md.as_bytes());
    (jp, mp)
}

/// Worker shutting down: never leave overrides / recording behind.
pub fn shutdown() {
    if active() {
        ACTIVE.store(false, Ordering::SeqCst);
    }
    reset_overrides();
    *lock(&RUN) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_nearest_rank() {
        let v: Vec<f32> = (1..=100).map(|x| x as f32).collect();
        let d = dist(&v);
        assert_eq!(d.n, 100);
        assert_eq!(d.p50, 50.0);
        assert_eq!(d.p95, 95.0);
        assert_eq!(d.p99, 99.0);
        assert_eq!(d.max, 100.0);
        assert!((d.mean - 50.5).abs() < 1e-9);
        assert_eq!(dist(&[]), Dist::default());
        assert_eq!(dist(&[7.0]).p99, 7.0);
    }

    #[test]
    fn frame_summary_excludes_idle_gaps() {
        let mut v = vec![10.0f32; 99];
        v.push(40.0);
        v.push(2000.0); // static screen keepalive gap: ignored
        let (avg, low1, mean, std, var) = frame_summary(&v);
        assert!((mean - 10.3).abs() < 1e-6);
        assert!((avg - 1000.0 / 10.3).abs() < 1e-3);
        assert!((low1 - 25.0).abs() < 1e-6);
        assert!(std > 0.0 && (std * std - var).abs() < 1e-9);
        assert_eq!(frame_summary(&[]), (0.0, 0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn histogram_percentiles() {
        let edges = [100u64, 200, 300];
        assert_eq!(hist_percentile_us(&[0, 0, 0, 0], &edges, 95.0), 0.0);
        assert_eq!(hist_percentile_us(&[90, 10, 0, 0], &edges, 50.0), 100.0);
        assert_eq!(hist_percentile_us(&[90, 10, 0, 0], &edges, 95.0), 200.0);
        assert_eq!(hist_percentile_us(&[1, 0, 0, 9], &edges, 99.0), 600.0); // open-ended bucket
    }

    #[test]
    fn parses_commands() {
        let p = |s: &str| parse_cmd(&serde_json::from_str::<Value>(s).unwrap());
        assert_eq!(p(r#"{"action":"start"}"#), Ok(BenchCmd::Start));
        assert_eq!(p(r#"{"action":"stop"}"#), Ok(BenchCmd::Stop));
        assert_eq!(p(r#"{"action":"cancel"}"#), Ok(BenchCmd::Cancel));
        assert_eq!(
            p(r#"{"action":"phase","name":"scroll","variant":"B","amf_input":"BGRA","game_priority":false,"amf_pipeline":false}"#),
            Ok(BenchCmd::Phase { name: "scroll".into(), variant: "B".into(), amf_input: Some("bgra".into()), game_priority: Some(false), amf_pipeline: Some(false), amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None })
        );
        assert_eq!(
            p(r#"{"action":"phase","name":"static"}"#),
            Ok(BenchCmd::Phase { name: "static".into(), variant: "A".into(), amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh: None, amf_drain: None })
        );
        assert!(p(r#"{"action":"phase"}"#).is_err());
        assert!(p(r#"{"action":"phase","name":"x","amf_input":"rgb"}"#).is_err());
        assert!(p(r#"{"action":"nope"}"#).is_err());
    }

    fn sample_report() -> Value {
        json!({
            "id": "t", "started": "x", "duration_s": 60.0, "host": {"timer_resolution_in_effect": {"current_ms": 1.0}},
            "static": {"amf.profile_level": "186", "amf.tier": "0", "amf.rc_skip_frame": "0", "lan.dscp": "EF 0xB8 set=false"},
            "phases": [
              {"name":"static","variant":"A","secs":10.0,"system":{"samples":10,"gpu_engine_own":{"VideoProcessing":{"mean":1.0,"max":2.0}}},"links":{}},
              {"name":"scroll","variant":"A","secs":15.0,"capture":{"path":"VideoProcessor NV12"},
               "encode":{"encode_ms":{"p99":4.0,"p95":3.0},"bitrate_kbps":30000.0},
               "send":{"fps_avg":60.0,"fps_low1":55.0,"drop_pct":0.0},
               "system":{"samples":15,"cpu_process_pct":{"mean":3.0},"gpu_engine_own":{"VideoProcessing":{"mean":22.0,"max":30.0},"3D":{"mean":2.0,"max":3.0}},"gpu_engine_total":{"3D":{"mean":50.0,"max":60.0}}},
               "links":{"usb":{"usb":{"link_speed":"high","write_ms_p95":6.0}},"lan":{"loss_permille":{"mean":20.0},"rtt_ms":{"p95":30.0},"aimd_rate_pct":{"mean":70.0},"packets_per_s":9000.0}},
               "lan_udp":{"send_errors":2,"send_would_block":5}},
              {"name":"scroll","variant":"B","overrides":"amf_input=bgra","secs":15.0,"encode":{"encode_ms":{"p95":2.5},"bitrate_kbps":30500.0},"system":{"gpu_engine_own":{"VideoProcessing":{"mean":0.5}}},"links":{}}
            ],
            "android": {"phases":[{"idx":0,"display_hz":60.0,"thermal":{"status":0}},{"idx":1,"display_hz":120.0,"decode_ms":{"p95":9.5},"thermal":{"status":2},"battery":{"power_mw_mean":3500.0}}],
                        "wifi":{"link_mbps":286.0,"rssi":-70.0,"standard":"wifi5"}}
        })
    }

    #[test]
    fn hints_map_measurements_to_decisions() {
        let h = hints(&sample_report());
        let has = |item: &str, level: &str, needle: &str| h.iter().any(|x| x.item == item && x.level == level && x.text.contains(needle));
        assert!(has("OPT-05", "warn", "USB link speed=high"), "{h:#?}");
        assert!(has("OPT-05", "warn", "p95=6.0"));
        assert!(has("OPT-01", "warn", "VideoProcessing"));
        assert!(has("OPT-02b", "info", "6.2"));
        assert!(has("OPT-02a", "ok", "rc_skip_frame=0"));
        assert!(has("OPT-07", "warn", "2.0%"));
        assert!(has("OPT-03b", "warn", "30.0 ms"));
        assert!(has("OPT-06", "warn", "WouldBlock"));
        assert!(has("OPT-06", "warn", "286"));
        assert!(has("OPT-04", "warn", "9.5"));
        assert!(has("OPT-10", "warn", "thermal"));
        assert!(has("OPT-01", "info", "A/B `scroll`"));
        assert!(has("OPT-03b", "info", "DSCP"));
        assert!(h.iter().any(|x| x.text.contains("Timer resolution hiệu lực 1.00")));
    }

    #[test]
    fn tear_hints_distinguish_torn_clean_and_uncovered() {
        let ph = |v: &str, checked: u32, torn: u32, colors: u32, sync: bool| json!({
            "name": "tear", "variant": v,
            "tear": {"checked": checked, "torn": torn, "distinct_colors": colors, "examples": ["khung #3 Y/U/V"]},
            "gpu_sync": {"enabled": sync, "slot_overruns": 0, "timeouts": 0},
        });
        let rep = json!({"phases": [ph("A", 800, 0, 6, true), ph("B", 800, 40, 6, false), ph("C", 800, 799, 6, true), ph("D", 800, 0, 1, true)]});
        let h = hints(&rep);
        let t: Vec<_> = h.iter().filter(|x| x.item == "TEAR").collect();
        assert_eq!(t.len(), 4, "{t:?}");
        assert_eq!(t[0].level, "ok");
        assert!(t[1].level == "warn" && t[1].text.contains("40/800") && t[1].text.contains("tắt"));
        assert!(t[2].text.contains("không phủ kín"));
        assert!(t[3].text.contains("không phủ"));
    }

    #[test]
    fn hints_empty_report() {
        let h = hints(&json!({"phases": []}));
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].level, "warn");
    }

    #[test]
    fn markdown_has_tables_and_hints() {
        let mut r = sample_report();
        r["hints"] = json!([{"level":"warn","item":"OPT-05","text":"cáp"}]);
        let md = to_markdown(&r);
        assert!(md.contains("# RemoteView benchmark t"));
        assert!(md.contains("| Chỉ số | static/A | scroll/A | scroll/B |"));
        assert!(md.contains("**CẢNH BÁO** [OPT-05] cáp"));
        assert!(md.contains("VideoProcessing"));
        assert!(md.contains("## Android"));
        assert!(md.contains("Liên kết USB"));
    }

    #[test]
    fn hints_understand_amd_engine_names_budget_and_static_floor() {
        let rep = json!({
            "static": {"stream.fps": "120", "settings.idle_fps": "10"},
            "phases": [
              {"name":"static","variant":"A","secs":10.0,"send":{"fps_sent":73.0},
               "capture":{"skipped_pointer_per_s":3.0,"dirty":{"area_pct_mean":0.02,"bbox":[1,2,30,40]}},
               "system":{"samples":10,"gpu_engine_own":{"Video Codec Engine":{"mean":20.0}}},"links":{}},
              {"name":"scroll","variant":"A","secs":20.0,"send":{"fps_sent":103.0,"fps_avg":103.0,"fps_low1":60.0},
               "encode":{"encode_ms":{"p99":14.1}},
               "system":{"samples":20,"gpu_engine_own":{"Video Processor":{"mean":0.0},"Video Codec Engine":{"mean":66.0},"3D":{"mean":0.5}}},"links":{}},
              {"name":"scroll","variant":"D","overrides":"amf_pipeline=off","secs":15.0,"send":{"fps_sent":100.0},"links":{}}
            ],
            "android": {"phases": [{"idx": 1}, {"idx": 7}]}
        });
        let h = hints(&rep);
        let has = |item: &str, lvl: &str, needle: &str| h.iter().any(|x| x.item == item && x.level == lvl && x.text.contains(needle));
        assert!(!h.iter().any(|x| x.text.contains("Không đọc được bộ đếm GPU Engine")));
        assert!(has("OPT-01", "ok", "Video"));
        assert!(has("-", "warn", "8.3 ms @ 120 fps"), "{h:?}");
        assert!(has("STATIC", "warn", "73 fps"));
        assert!(has("AMF-PIPE", "info", "Engine mã hoá video"));
        assert!(has("AMF-PIPE", "warn", "103 fps < 120"));
        assert_eq!(android_phase_label(&rep, &rep["android"]["phases"][0]), "scroll/A");
        assert_eq!(android_phase_label(&rep, &rep["android"]["phases"][1]), "#7");
    }

    #[test]
    fn phase_lifecycle_records_and_restores_overrides() {
        // One test owns the global recorder (statics are process-wide).
        shutdown();
        assert!(!active());
        on_encode(1.0, 100, false); // inactive: ignored
        start([0, 0, 1920, 1080], "test");
        assert!(active());
        note("amf.pipeline", "pipelined (depth 2, QueryOutput timeout 1 ms)");
        phase("static", "A", None, None, None, None, None, None, None);
        on_capture(0.5, Some(0.2), true);
        on_encode(2.0, 1000, false);
        on_encode(4.0, 9000, true);
        on_frame_sent(true, 0.1, 0.2);
        std::thread::sleep(Duration::from_millis(5));
        on_frame_sent(true, 0.1, 0.2);
        on_queue_drop();
        phase("scroll", "B", Some("bgra"), Some(false), None, Some(3), None, None, None);
        assert_eq!(amf_depth_override(), Some(3));
        note("amf.pipeline", "synchronous (QueryOutput timeout 4 ms)"); // encoder rebuilt by the override
        assert_eq!(amf_input_override(), Some(true));
        assert_eq!(game_priority_override(), Some(false));
        assert!(take_rebuild());
        assert!(!take_rebuild());
        on_encode(3.0, 2000, false);
        {
            let g = lock(&RUN);
            let run = g.as_ref().unwrap();
            assert_eq!(run.phases.len(), 2);
            let rep = build_report(run, None, false);
            let p0 = &rep["phases"][0];
            assert_eq!(p0["capture"]["path"], "VideoProcessor NV12");
            assert_eq!(p0["encode"]["idr_count"], 1);
            assert_eq!(p0["encode"]["frames"], 2);
            assert_eq!(p0["send"]["queue_drops"], 1);
            assert_eq!(rep["phases"][1]["overrides"], "amf_input=bgra,game_priority=off,amf_depth=3");
            // The header read-back is the baseline phase's, not the encoder left by the last A/B phase.
            assert!(rep["static"]["amf.pipeline"].as_str().unwrap().starts_with("pipelined (depth 2"), "{}", rep["static"]);
            assert!(rep["phases"][0]["notes"]["amf.pipeline"].as_str().unwrap().starts_with("pipelined"));
            assert!(rep["phases"][0]["late"]["interval_hist"].is_array());
        }
        let out = take_outbox();
        assert_eq!(out[0].0, rv_proto::bench_action::START);
        assert_eq!(out[1], (rv_proto::bench_action::PHASE, 0, 0));
        stop(true); // cancel: everything reverted
        assert!(!active());
        assert_eq!(amf_input_override(), None);
        assert_eq!(game_priority_override(), None);
        assert_eq!(amf_depth_override(), None);
        assert!(take_rebuild(), "cancel restores the user's settings by rebuilding once");
        assert!(lock(&RUN).is_none());
        assert_eq!(take_outbox().last().map(|x| x.0), Some(rv_proto::bench_action::CANCEL));
        shutdown();
        // A pipeline-only override (no input/priority change) must also be rebuilt away on stop.
        start([0, 0, 100, 100], "test");
        phase("gradient", "D", None, None, Some(false), None, None, None, None);
        assert!(take_rebuild());
        stop(true);
        assert!(take_rebuild(), "an amf_pipeline-only override must also be rebuilt away");
        shutdown();
    }

    #[test]
    fn parse_depth() {
        let p = |t: &str| parse_cmd(&serde_json::from_str::<Value>(t).unwrap());
        assert!(matches!(p(r#"{"action":"phase","name":"g","amf_depth":3}"#), Ok(BenchCmd::Phase { amf_depth: Some(3), .. })));
        assert!(matches!(p(r#"{"action":"phase","name":"g"}"#), Ok(BenchCmd::Phase { amf_depth: None, .. })));
        assert!(p(r#"{"action":"phase","name":"g","amf_depth":9}"#).is_err());
        assert!(matches!(p(r#"{"action":"phase","name":"g","intra_refresh_frames":0}"#), Ok(BenchCmd::Phase { intra_refresh: Some(0), .. })));
        assert!(matches!(p(r#"{"action":"phase","name":"g","intra_refresh_frames":60}"#), Ok(BenchCmd::Phase { intra_refresh: Some(60), .. })));
        assert!(matches!(p(r#"{"action":"phase","name":"g"}"#), Ok(BenchCmd::Phase { intra_refresh: None, .. })));
        assert!(p(r#"{"action":"phase","name":"g","intra_refresh_frames":3}"#).is_err());
        assert!(matches!(p(r#"{"action":"phase","name":"gradient","variant":"G","amf_drain":false}"#), Ok(BenchCmd::Phase { amf_drain: Some(false), .. })));
        assert!(matches!(p(r#"{"action":"phase","name":"gradient","variant":"A"}"#), Ok(BenchCmd::Phase { amf_drain: None, .. })));
    }

    #[test]
    fn bimodal_ratio_flags_second_peak_and_stays_zero_when_tight() {
        let tight = vec![7.4f32, 7.5, 7.6, 7.5, 7.8, 7.4, 7.5, 7.7, 7.6, 7.5];
        assert_eq!(bimodal_ratio_pct(&tight), 0.0);
        // 8 frames at 5.2 ms + 2 frames at 13.5 ms (> 1.5 * 5.2 = 7.8 ms) => 20%
        let bimodal = vec![5.2f32, 5.1, 5.3, 5.2, 5.2, 5.1, 5.3, 5.2, 13.5, 13.6];
        assert!((bimodal_ratio_pct(&bimodal) - 20.0).abs() < 0.01);
        assert_eq!(bimodal_ratio_pct(&[]), 0.0);
    }

    #[test]
    fn resil_baseline_averages_non_a_gradient_phases() {
        let rep = json!({"phases": [
            {"name": "gradient", "variant": "A", "overrides": "", "encode": {"bitrate_kbps": 48000.0}, "resilience": {"mechanism": "intra refresh 60f"}},
            {"name": "gradient", "variant": "B", "overrides": "amf_input=bgra", "encode": {"bitrate_kbps": 38000.0}, "resilience": {"mechanism": "intra refresh 60f"}},
            {"name": "gradient", "variant": "E", "overrides": "amf_depth=3", "encode": {"bitrate_kbps": 40000.0}, "resilience": {"mechanism": "intra refresh 60f"}},
            {"name": "gradient", "variant": "F", "overrides": "intra_refresh=off", "encode": {"bitrate_kbps": 38500.0}, "resilience": {"mechanism": "periodic IDR 5s"}},
        ]});
        let ps: Vec<&Value> = rep["phases"].as_array().unwrap().iter().collect();
        let (kbps, label, mech) = resil_baseline_kbps(&ps).unwrap();
        assert!((kbps - 39000.0).abs() < 0.01);
        assert_eq!(label, "TB gradient/B,E");
        assert_eq!(mech, "intra refresh 60f");
        let h = hints(&rep);
        assert!(h.iter().any(|x| x.item == "RESIL" && x.text.contains("TB gradient/B,E") && x.text.contains("+1.3%")), "{h:?}");
    }

    fn at(base: Instant, ms: f64) -> Instant {
        base + Duration::from_secs_f64(ms / 1000.0)
    }

    /// 120 fps stream (8.33 ms) with one 30 ms hole whose DWM present gap is the stage that spiked.
    fn synthetic(spike: Stage) -> (Vec<Instant>, StageLog) {
        let base = Instant::now();
        let mut log = StageLog::default();
        let mut sent = Vec::new();
        let mut t = 0.0;
        for i in 0..100 {
            t += if i == 50 { 30.0 } else { 8.33 };
            sent.push(at(base, t));
            for st in STAGES {
                let mut v = match st {
                    Stage::DwmGap => 8.33,
                    Stage::EncodeLat => 9.0,
                    _ => 0.5,
                };
                if i == 50 && st == spike {
                    v += 25.0;
                }
                log.ev[st as usize].push((at(base, t - 1.0), v as f32));
            }
        }
        (sent, log)
    }

    #[test]
    fn late_frames_are_blamed_on_the_spiking_stage() {
        for st in STAGES {
            let (sent, log) = synthetic(st);
            let r = attribute_late(&sent, &log, 8.333);
            assert_eq!(r.late, 1, "{st:?}");
            assert_eq!(r.causes, vec![(st.key().to_string(), 1)], "{st:?}");
            assert!((r.worst_ms - 30.0).abs() < 0.5);
        }
    }

    #[test]
    fn late_interval_without_culprit_is_idle_repeat_or_unexplained() {
        let base = Instant::now();
        let sent = [at(base, 0.0), at(base, 16.7), at(base, 33.4)];
        let mut log = StageLog::default();
        assert_eq!(attribute_late(&sent, &log, 8.333).causes, vec![(CAUSE_UNEXPLAINED.to_string(), 2)]);
        log.repeats.push(at(base, 16.0));
        log.repeats.push(at(base, 32.0));
        assert_eq!(attribute_late(&sent, &log, 8.333).causes, vec![(CAUSE_IDLE_REPEAT.to_string(), 2)]);
        // >500 ms keepalive gaps are not stutter
        let r = attribute_late(&[at(base, 0.0), at(base, 900.0)], &log, 8.333);
        assert_eq!((r.late, r.idle_gaps), (0, 1));
    }

    #[test]
    fn histogram_buckets() {
        let h = interval_hist(&[3.0, 8.3, 8.4, 17.0, 600.0]);
        assert_eq!(h.len(), HIST_EDGES_MS.len() + 1);
        assert_eq!(h[0], 1);
        assert_eq!(h[4], 2); // 8-9
        assert_eq!(h.iter().sum::<u32>(), 5);
        assert_eq!(*h.last().unwrap(), 1);
        assert_eq!(hist_label(0), "0-4 ms");
        assert_eq!(hist_label(HIST_EDGES_MS.len()), ">500 ms");
    }

    #[test]
    fn idle_fps_hint_explains_ltpo_tradeoff() {
        let rep = json!({"static": {"settings.idle_fps": "60", "stream.fps": "120"}, "phases": [{"name": "static", "variant": "A", "send": {"fps_sent": 77.0}}]});
        let h = hints(&rep);
        assert!(h.iter().any(|x| x.item == "LTPO" && x.level == "info" && x.text.contains("10-20") && x.text.contains("60")), "{h:?}");
        let rep = json!({"static": {"settings.idle_fps": "10"}, "phases": [{"name": "static", "variant": "A", "send": {"fps_sent": 10.0}}]});
        assert!(!hints(&rep).iter().any(|x| x.item == "LTPO"));
    }
}
