//! Worker thread owning the `ClientSession`. Everything session-related runs
//! here; other threads talk to it over a channel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rv_crypto::Keypair;
use rv_proto::{ControlMessage, MicState};
use rv_session::{ClientSession, DatagramIo, USB_HOST_ID};

use crate::audio_dsp::AudioDspPipeline;
use crate::glue::{
    deliver_client_event, log_chunks, state, EventSink, HelloConfig, InputTranslator, UiInput,
    AUDIO_CODEC_OPUS, AUDIO_CODEC_PCM,
};

const RX_POOL_MAX_BUFS: usize = 128;
const RX_POOL_MAX_BUF_CAP: usize = 65_536;

pub enum Command {
    Datagram(Vec<u8>),
    Input(UiInput),
    Control(ControlMessage),
    /// Set quality (1..=100) and optional resolution/FPS (0 = keep current).
    SetStreamQuality { quality: u8, width: u16, height: u16, fps: u16 },
    /// Set max FPS (1..=240) while preserving the worker's current quality level.
    SetMaxFps(u16),
    /// Report latest hardware MediaCodec decode time in microseconds.
    DecodeUs(u32),
    /// Upload a log file to the host as `LogChunk`s (paced by the worker loop).
    UploadLog { name: String, data: Vec<u8> },
    /// Push 48 kHz mono s16le microphone PCM captured on Android into AEC3 + Opus uplink.
    PushMicPcm(Vec<i16>),
    /// Update output route so software AEC3 bypasses when a headset is connected.
    SetMicRoute { is_headset: bool },
    /// Report current Android microphone capture state to the host (`MicState`).
    SendMicState(MicState),
    Shutdown,
}

/// Default quality level matching `StreamSettings.qualityPercent`.
const DEFAULT_QUALITY: u8 = 85;
/// Maximum number of additional queued commands drained per loop pass after `recv_timeout`.
const MAX_CMD_BATCH: usize = 64;
/// Re-send handshake msg1 if msg2 has not arrived: fast at first (a lost first packet must not cost
/// 2 s), then every 2 s. The host accepts one msg1 per 500 ms.
fn handshake_retry_after(attempt: u32) -> Duration {
    match attempt {
        0 => Duration::from_millis(600),
        1 => Duration::from_millis(1200),
        _ => Duration::from_secs(2),
    }
}
/// LAN only: no datagram at all / no completed handshake this long after connecting -> FAILED with
/// a diagnosis (firewall, other network, AP isolation, local-network permission).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Extra `FeedbackStats` is sent at most this often when the loss estimate rises (host reacts
/// with FEC / bitrate within ~RTT instead of waiting for the 1 s cadence).
const FEEDBACK_FAST_MIN_INTERVAL: Duration = Duration::from_millis(250);
/// Log chunks sent per worker loop pass (~2 ms): paces an upload to a few MB/s.
const LOG_CHUNKS_PER_PASS: usize = 8;
/// After the handshake the host immediately sends DisplayConfigChange; silence
/// means the host rejected msg3 (wrong PIN) or went away.
const POST_HANDSHAKE_SILENCE: Duration = Duration::from_secs(4);
const TICK: Duration = Duration::from_millis(100);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on flushing queued log chunks when the session is shutting down.
const LOG_FLUSH_ON_SHUTDOWN: Duration = Duration::from_millis(2500);

pub struct WorkerHandle {
    tx: Sender<Command>,
    decode_us: Arc<AtomicU32>,
    health: Arc<rv_session::VideoHealth>,
    rx_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    join: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub fn send(&self, c: Command) -> bool {
        self.tx.send(c).is_ok()
    }

    /// Clone the underlying command channel sender (used by background UDP readers).
    pub fn sender(&self) -> Sender<Command> {
        self.tx.clone()
    }

    /// Borrow a recycled datagram buffer sized to `len` (zero heap allocation once warmed).
    pub fn take_datagram_buf(&self, len: usize) -> Vec<u8> {
        take_pooled_buf(&self.rx_pool, len)
    }

    /// Clone the shared datagram buffer pool handle (for reader threads / JNI push).
    pub fn rx_pool(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
        Arc::clone(&self.rx_pool)
    }

    /// Lock-free update of the latest video decode duration in microseconds,
    /// reported to the host in periodic `FeedbackStats`.
    pub fn report_decode_us(&self, decode_us: u32) {
        self.decode_us.store(decode_us, Ordering::Relaxed);
    }

    pub fn decode_us_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.decode_us)
    }

    pub fn health_handle(&self) -> Arc<rv_session::VideoHealth> {
        Arc::clone(&self.health)
    }

    /// Video-stream health counters as `"<frames> <keyframes> <gaps> <missing> <late> <corrupt> <evicted>
    /// <idr_sent> <idr_resent>"` (see [`rv_session::VideoHealth::format_wire`]).
    pub fn health_text(&self) -> String {
        self.health.format_wire()
    }

    /// Stop the worker and wait for it.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub(crate) fn take_pooled_buf(pool: &Mutex<Vec<Vec<u8>>>, len: usize) -> Vec<u8> {
    let mut buf = pool
        .lock()
        .ok()
        .and_then(|mut p| p.pop())
        .unwrap_or_else(|| Vec::with_capacity(len.max(2048)));
    buf.resize(len, 0);
    buf
}

fn recycle_pooled_buf(pool: &Mutex<Vec<Vec<u8>>>, mut buf: Vec<u8>) {
    if buf.capacity() <= RX_POOL_MAX_BUF_CAP {
        if let Ok(mut p) = pool.lock() {
            if p.len() < RX_POOL_MAX_BUFS {
                buf.clear();
                p.push(buf);
            }
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Start a session worker (default unreliable/LAN mode). Fails synchronously on
/// a bad OTP / key generation.
pub fn spawn<I, S>(io: I, sink: S, cfg: HelloConfig) -> Result<WorkerHandle, String>
where
    I: DatagramIo + Send + 'static,
    S: EventSink + Send + 'static,
{
    spawn_with_reliability(io, sink, cfg, false)
}

/// Start a session worker configured for a reliable point-to-point link
/// (USB AOA / ADB), enabling fast idle timeouts and `HS_STEP_RESET` recovery.
pub fn spawn_reliable<I, S>(io: I, sink: S, cfg: HelloConfig) -> Result<WorkerHandle, String>
where
    I: DatagramIo + Send + 'static,
    S: EventSink + Send + 'static,
{
    spawn_with_reliability(io, sink, cfg, true)
}

fn spawn_with_reliability<I, S>(
    io: I,
    mut sink: S,
    cfg: HelloConfig,
    reliable: bool,
) -> Result<WorkerHandle, String>
where
    I: DatagramIo + Send + 'static,
    S: EventSink + Send + 'static,
{
    if reliable {
        // USB link: no native UDP reader thread; drop a stale TID from an earlier LAN session.
        crate::glue::forget_current_thread(crate::glue::ThreadRole::UdpRecv);
    }
    let kp = Keypair::generate().map_err(|e| e.to_string())?;
    let mut client =
        ClientSession::new(io, kp, &cfg.otp, USB_HOST_ID).map_err(|e| format!("invalid PIN: {e}"))?;
    if reliable {
        client.set_reliable(true);
    }
    let health = client.health();
    let (tx, rx) = mpsc::channel();
    let decode_us = Arc::new(AtomicU32::new(0));
    let decode_us_worker = Arc::clone(&decode_us);
    let rx_pool = Arc::new(Mutex::new(Vec::with_capacity(32)));
    let rx_pool_worker = Arc::clone(&rx_pool);
    let join = std::thread::Builder::new()
        .name("rv-session".into())
        .spawn(move || {
            crate::glue::tune_current_thread(crate::glue::ThreadRole::Session);
            run(client, &mut sink, &cfg, rx, decode_us_worker, rx_pool_worker, reliable);
            crate::glue::forget_current_thread(crate::glue::ThreadRole::Session);
            sink.state(state::CLOSED, None);
        })
        .map_err(|e| e.to_string())?;
    Ok(WorkerHandle { tx, decode_us, health, rx_pool, join: Some(join) })
}

struct LoopState {
    translator: InputTranslator,
    rx_bytes: u64,
    heard_since_established: bool,
    current_quality: u8,
    upload: VecDeque<ControlMessage>,
    /// Datagrams received since the worker started (0 after 10 s = nothing reaches us).
    total_dg: u64,
    last_kbps: u32,
    last_fb: Instant,
    last_fb_loss: u16,
    idr_logged: u64,
    /// Sum of the "something went wrong" video counters at the last `video-health` log line.
    health_logged: u64,
    last_health_log: Instant,
    /// Second-line JNI boundary epoch gate: drops non-key P-frames after connect or StreamConfig change.
    video_gate_cfg: Option<(u8, u16, u16)>,
    video_gate_await_key: bool,
    rx_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    audio_dsp: AudioDspPipeline,
}

/// Process a single command; returns `true` when the worker should shut down.
fn handle_cmd<I: DatagramIo>(
    cmd: Command,
    client: &mut ClientSession<I>,
    st: &mut LoopState,
    decode_us: &AtomicU32,
) -> bool {
    match cmd {
        Command::Datagram(d) => {
            st.rx_bytes += d.len() as u64;
            st.total_dg += 1;
            let was_established = client.is_established();
            let is_hs = d.first() == Some(&rv_session::HS_MAGIC);
            if let Err(e) = client.handle_datagram(&d) {
                log::debug!("datagram dropped: {e}");
            } else if was_established && client.is_established() && !is_hs {
                st.heard_since_established = true;
            }
            recycle_pooled_buf(&st.rx_pool, d);
        }
        Command::Input(i) => {
            for ev in st.translator.translate(i) {
                if let Err(e) = client.send_input(ev) {
                    log::debug!("input dropped: {e}");
                }
            }
        }
        Command::Control(ControlMessage::RequestIdr) => {
            if let Err(e) = client.request_idr() {
                log::debug!("RequestIdr dropped: {e}");
            }
        }
        Command::Control(c) => {
            if let Err(e) = client.send_control(c) {
                log::debug!("control dropped: {e}");
            }
        }
        Command::SetStreamQuality { quality, width, height, fps } => {
            let quality = quality.clamp(1, 100);
            st.current_quality = quality;
            if let Err(e) = client.send_control(ControlMessage::QualitySliderUpdate {
                quality,
                width,
                height,
                fps,
            }) {
                log::debug!("quality update dropped: {e}");
            }
        }
        Command::SetMaxFps(fps) => {
            let fps = fps.clamp(1, 240);
            if let Err(e) = client.send_control(ControlMessage::QualitySliderUpdate {
                quality: st.current_quality,
                width: 0,
                height: 0,
                fps,
            }) {
                log::debug!("max fps update dropped: {e}");
            }
        }
        Command::DecodeUs(us) => {
            decode_us.store(us, Ordering::Relaxed);
        }
        Command::UploadLog { name, data } => st.upload.extend(log_chunks(&name, &data)),
        Command::PushMicPcm(pcm) => {
            for pkt in st.audio_dsp.push_mic_pcm(&pcm) {
                if let Err(e) = client.send_audio(&pkt) {
                    log::debug!("mic audio dropped: {e}");
                }
            }
        }
        Command::SetMicRoute { is_headset } => {
            st.audio_dsp.set_headset_route(is_headset);
        }
        Command::SendMicState(mic_state) => {
            if let Err(e) = client.send_mic_state(&mic_state) {
                log::debug!("mic state dropped: {e}");
            }
        }
        Command::Shutdown => return true,
    }
    false
}

/// Sends `FeedbackStats`; returns `(rtt_us, loss_permille)`.
fn send_feedback<I: DatagramIo>(
    client: &mut ClientSession<I>,
    decode_us: &AtomicU32,
    st: &mut LoopState,
    now: Instant,
) -> (u32, u16) {
    let rtt_us = client.rtt_us().unwrap_or(0);
    let loss_permille = client.loss_permille();
    if let Err(e) = client.send_control(ControlMessage::FeedbackStats {
        rtt_us,
        loss_permille,
        recv_kbps: st.last_kbps,
        decode_us: decode_us.load(Ordering::Relaxed),
    }) {
        log::debug!("feedback stats dropped: {e}");
    }
    st.last_fb = now;
    st.last_fb_loss = loss_permille;
    (rtt_us, loss_permille)
}

fn run<I: DatagramIo, S: EventSink>(
    mut client: ClientSession<I>,
    sink: &mut S,
    cfg: &HelloConfig,
    rx: Receiver<Command>,
    decode_us: Arc<AtomicU32>,
    rx_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    reliable: bool,
) {
    sink.state(state::CONNECTING, None);
    if let Err(e) = client.start() {
        sink.state(state::FAILED, Some(&format!("handshake start: {e}")));
        return;
    }
    let mut last_start = Instant::now();
    let mut connect_started = Instant::now();
    let mut attempt: u32 = 0;
    let mut timeout_reported = false;
    let mut established_at: Option<Instant> = None;
    let mut failed = false;
    let mut last_tick = Instant::now();
    let mut last_stats = Instant::now();
    let mut st = LoopState {
        translator: InputTranslator::default(),
        rx_bytes: 0,
        heard_since_established: false,
        current_quality: DEFAULT_QUALITY,
        upload: VecDeque::new(),
        total_dg: 0,
        last_kbps: 0,
        last_fb: Instant::now(),
        last_fb_loss: 0,
        idr_logged: 0,
        health_logged: 0,
        last_health_log: Instant::now(),
        video_gate_cfg: None,
        video_gate_await_key: true,
        rx_pool,
        audio_dsp: AudioDspPipeline::new(),
    };

    loop {
        let mut shutdown = false;
        // Event-driven: sleep until a command/datagram arrives or the next periodic deadline (tick /
        // stats). Only an active log upload needs the short pacing timeout.
        let wait = if st.upload.is_empty() {
            let now = Instant::now();
            (last_tick + TICK)
                .saturating_duration_since(now)
                .min((last_stats + STATS_INTERVAL).saturating_duration_since(now))
                .max(Duration::from_millis(1))
        } else {
            Duration::from_millis(2)
        };
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                if handle_cmd(cmd, &mut client, &mut st, &decode_us) {
                    shutdown = true;
                } else {
                    for _ in 0..MAX_CMD_BATCH {
                        match rx.try_recv() {
                            Ok(cmd) => {
                                if handle_cmd(cmd, &mut client, &mut st, &decode_us) {
                                    shutdown = true;
                                    break;
                                }
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                shutdown = true;
                                break;
                            }
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => shutdown = true,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if shutdown {
            break;
        }

        for _ in 0..LOG_CHUNKS_PER_PASS {
            let Some(c) = st.upload.pop_front() else { break };
            if let Err(e) = client.send_control(c) {
                log::warn!("log upload aborted: {e}");
                st.upload.clear();
            }
        }

        while let Some(ev) = client.poll_event() {
            match &ev {
                rv_session::ClientEvent::Established { .. } => {
                    established_at = Some(Instant::now());
                    st.video_gate_cfg = None;
                    st.video_gate_await_key = true;
                    if let Err(e) = client.send_control(cfg.hello_message()) {
                        log::warn!("hello failed: {e}");
                    }
                    if let Some(info) = cfg.device_info_message() {
                        if let Err(e) = client.send_control(info) {
                            log::warn!("device info failed: {e}");
                        }
                    }
                }
                rv_session::ClientEvent::Disconnected => {
                    // Host vanished/restarted: go back to handshaking (retried by the tick below).
                    established_at = None;
                    st.heard_since_established = false;
                    st.video_gate_cfg = None;
                    st.video_gate_await_key = true;
                    st.upload.clear();
                    failed = false;
                    last_start = Instant::now();
                    connect_started = last_start;
                    timeout_reported = false;
                    st.total_dg = 0;
                    attempt = 0;
                    st.audio_dsp.reset_on_disconnect();
                    let _ = client.start();
                }
                rv_session::ClientEvent::Frame(f) => {
                    if established_at.is_some() {
                        st.heard_since_established = true;
                    }
                    if st.video_gate_await_key && !f.keyframe {
                        // Belt-and-suspenders JNI gate: never forward non-key P-frames across JNI
                        // until an `is_key` frame arrives after connect / VideoConfig epoch change.
                        if let rv_session::ClientEvent::Frame(dropped) = ev {
                            client.recycle_frame_buf(dropped.data);
                        }
                        client.ensure_idr_requested(Instant::now());
                        continue;
                    }
                    if f.keyframe {
                        st.video_gate_await_key = false;
                    }
                }
                rv_session::ClientEvent::Audio(_) => {
                    if established_at.is_some() {
                        st.heard_since_established = true;
                    }
                    if let rv_session::ClientEvent::Audio(a) = ev {
                        let pts_us = i64::from(a.capture_ts_us);
                        if let Some(pcm_bytes) = st.audio_dsp.decode_downlink_and_feed_render(&a.payload) {
                            sink.audio(pcm_bytes, pts_us, AUDIO_CODEC_PCM);
                        } else {
                            sink.audio(&a.payload, pts_us, AUDIO_CODEC_OPUS);
                        }
                    }
                    continue;
                }
                rv_session::ClientEvent::MicConfig(cfg) => {
                    if established_at.is_some() {
                        st.heard_since_established = true;
                    }
                    st.audio_dsp.apply_mic_config(cfg.clone());
                }
                rv_session::ClientEvent::MicTelemetry(telem) => {
                    if established_at.is_some() {
                        st.heard_since_established = true;
                    }
                    st.audio_dsp.apply_mic_telemetry(telem.clone());
                }
                rv_session::ClientEvent::Control(ctrl) => {
                    if let ControlMessage::MicConfig(cfg) = ctrl {
                        st.audio_dsp.apply_mic_config(cfg.clone());
                    } else if let ControlMessage::MicTelemetry(telem) = ctrl {
                        st.audio_dsp.apply_mic_telemetry(telem.clone());
                    }
                    if established_at.is_some() {
                        st.heard_since_established = true;
                    }
                    if let ControlMessage::StreamConfig { codec, width, height, .. } = ctrl {
                        let key = (*codec, *width, *height);
                        if st.video_gate_cfg != Some(key) {
                            st.video_gate_cfg = Some(key);
                            st.video_gate_await_key = true;
                        }
                    }
                }
            }
            if let Some(frame_buf) = deliver_client_event(sink, ev) {
                client.recycle_frame_buf(frame_buf);
            }
        }

        let now = Instant::now();
        if now.duration_since(last_tick) >= TICK {
            last_tick = now;
            client.tick(now);
            st.audio_dsp.feed_render_silence_if_idle();
            if established_at.is_none() && now.duration_since(last_start) >= handshake_retry_after(attempt) {
                last_start = now;
                attempt = attempt.saturating_add(1);
                let _ = client.start();
            }
            if established_at.is_none()
                && !reliable
                && !timeout_reported
                && now.duration_since(connect_started) >= CONNECT_TIMEOUT
            {
                timeout_reported = true;
                let secs = CONNECT_TIMEOUT.as_secs();
                let msg = if st.total_dg == 0 {
                    format!(
                        "Không nhận phản hồi từ laptop sau {secs} s — kiểm tra điện thoại/tablet và laptop cùng Wi-Fi, \
                         tường lửa Windows (UDP 47800), Wi-Fi có bật cách ly thiết bị (AP isolation) và quyền Mạng nội bộ của app"
                    )
                } else {
                    format!(
                        "Laptop có phản hồi ({} gói) nhưng bắt tay không hoàn tất sau {secs} s — thử lại; nếu lặp lại, cập nhật cả \
                         app Android và host Windows lên cùng phiên bản",
                        st.total_dg
                    )
                };
                log::warn!("lan connect timeout: {msg}");
                sink.state(state::FAILED, Some(&msg));
            }
            if let Some(t) = established_at {
                if !st.heard_since_established && !failed && now.duration_since(t) >= POST_HANDSHAKE_SILENCE {
                    failed = true;
                    sink.state(
                        state::FAILED,
                        Some("Chưa nhận dữ liệu từ host sau khi bắt tay (mất gói bắt tay hoặc host khác phiên bản/mã) — thử kết nối lại"),
                    );
                }
            }
            // Loss just went up: tell the host now (FEC floor / bitrate) instead of at the next 1 s tick.
            if client.is_established()
                && now.duration_since(st.last_fb) >= FEEDBACK_FAST_MIN_INTERVAL
                && client.loss_permille() > st.last_fb_loss
            {
                send_feedback(&mut client, &decode_us, &mut st, now);
            }
            let idr = client.idr_requests();
            if idr != st.idr_logged {
                log::info!("loss: sent RequestIdr #{idr} (loss {} permille)", client.loss_permille());
                st.idr_logged = idr;
            }
            // Every frame that did not reach the decoder in order is a hole in the P chain (frozen block):
            // log the counters whenever one of them moves (at most once a second).
            let h = client.health();
            let bad = [&h.gaps, &h.late_dropped, &h.corrupt, &h.evicted, &h.idr_resent]
                .iter()
                .map(|a| a.load(Ordering::Relaxed))
                .sum::<u64>();
            if bad != st.health_logged && now.duration_since(st.last_health_log) >= Duration::from_secs(1) {
                st.health_logged = bad;
                st.last_health_log = now;
                log::warn!(
                    "video-health (frames keyframes gaps missing late corrupt evicted idr_sent idr_resent): {}",
                    h.format_wire()
                );
            }
        }
        if now.duration_since(last_stats) >= STATS_INTERVAL {
            let secs = now.duration_since(last_stats).as_secs_f32();
            last_stats = now;
            let kbps = (st.rx_bytes as f32 * 8.0 / 1000.0 / secs) as i32;
            st.rx_bytes = 0;
            st.last_kbps = kbps.max(0) as u32;
            if client.is_established() {
                let (rtt_us, loss_permille) = send_feedback(&mut client, &decode_us, &mut st, now);
                sink.stats(rtt_us as f32 / 1000.0, kbps, loss_permille as f32 / 10.0);
            } else {
                sink.stats(0.0, kbps, 0.0);
            }
        }
    }

    // Shutdown must not cut an active log upload short: flush what is still
    // queued (bounded wait, lightly paced), but skip immediately when nothing
    // is queued or the session is disconnected.
    if !st.upload.is_empty() && client.is_established() {
        let deadline = Instant::now() + LOG_FLUSH_ON_SHUTDOWN;
        while !st.upload.is_empty() && client.is_established() && Instant::now() < deadline {
            for _ in 0..LOG_CHUNKS_PER_PASS {
                let Some(c) = st.upload.pop_front() else { break };
                if let Err(e) = client.send_control(c) {
                    log::warn!("log flush aborted: {e}");
                    st.upload.clear();
                    break;
                }
            }
            if !st.upload.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glue::{kbps_to_quality, Outgoing};
    use rv_session::mem::{drain, queue, MemIo};
    use rv_session::{HostEvent, HostSession};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Rec {
        events: Arc<Mutex<Vec<Outgoing>>>,
        stats: Arc<Mutex<Vec<(f32, i32, f32)>>>,
    }
    impl EventSink for Rec {
        fn video(&mut self, d: &[u8], p: i64, f: i32) {
            self.events.lock().unwrap().push(Outgoing::Video { data: d.to_vec(), pts_us: p, flags: f });
        }
        fn audio(&mut self, d: &[u8], p: i64, c: i32) {
            self.events.lock().unwrap().push(Outgoing::Audio { data: d.to_vec(), pts_us: p, codec: c });
        }
        fn state(&mut self, s: i32, m: Option<&str>) {
            self.events.lock().unwrap().push(Outgoing::State { state: s, message: m.map(str::to_string) });
        }
        fn stats(&mut self, rtt_ms: f32, bitrate_kbps: i32, loss_percent: f32) {
            self.stats.lock().unwrap().push((rtt_ms, bitrate_kbps, loss_percent));
        }
        fn cursor_shape(&mut self, w: i32, h: i32, hot_x: i32, hot_y: i32, rgba: &[u8]) {
            self.events.lock().unwrap().push(Outgoing::CursorShape { w, h, hot_x, hot_y, rgba: rgba.to_vec() });
        }
        fn cursor_pos(&mut self, x: i32, y: i32, visible: bool) {
            self.events.lock().unwrap().push(Outgoing::CursorPos { x, y, visible });
        }
        fn mic_config(&mut self, cfg: &rv_proto::MicConfig) {
            self.events.lock().unwrap().push(Outgoing::MicConfig(cfg.clone()));
        }
        fn mic_telemetry(&mut self, telem: &rv_proto::MicTelemetry) {
            self.events.lock().unwrap().push(Outgoing::MicTelemetry(telem.clone()));
        }
    }

    fn cfg(otp: &str) -> HelloConfig {
        HelloConfig { otp: otp.into(), width: 1280, height: 800, refresh_hz: 60, codecs: rv_proto::codec_mask::H264, device_name: String::new() }
    }

    #[test]
    fn rejects_bad_otp() {
        let rec = Rec::default();
        let io = MemIo::new(queue(), 0.0, 1);
        assert!(spawn(io, rec, cfg("12")).is_err());
    }

    #[test]
    fn end_to_end_with_host_session() {
        let (to_host, to_client) = (queue(), queue());
        let mut host = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 1),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        let rec = Rec::default();
        let mut w = spawn(MemIo::new(to_host.clone(), 0.0, 2), rec.clone(), cfg("654321")).unwrap();

        let frame: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut sent_video = false;
        let mut got_hello = false;
        let mut got_touch = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        let done = |rec: &Rec| {
            let g = rec.events.lock().unwrap();
            g.iter().any(|o| matches!(o, Outgoing::Video { .. }))
                && g.iter().any(|o| matches!(o, Outgoing::Audio { .. }))
        };
        while Instant::now() < deadline && !(done(&rec) && got_hello && got_touch) {
            for d in drain(&to_host) {
                host.handle_datagram(&d).unwrap();
            }
            while let Some(ev) = host.poll_event() {
                match ev {
                    HostEvent::Established { .. } => {
                        host.send_control(ControlMessage::DisplayConfigChange { w: 1280, h: 800, fps: 60 }).unwrap();
                        host.send_video_frame(1, 1000, &frame, true).unwrap();
                        let mut enc = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay).unwrap();
                        let opus_frame = enc.encode_vec(&[500i16; 960], 400).unwrap();
                        host.send_audio(0, 2000, 10, 0x21, opus_frame).unwrap();
                        sent_video = true;
                        w.send(Command::Input(UiInput::Touch { id: 1, x: 100, y: 200, phase: 0, pressure: 512 }));
                    }
                    HostEvent::Control(ControlMessage::Hello { max_w, max_h, max_fps, .. }) => {
                        assert_eq!((max_w, max_h, max_fps), (1280, 800, 60));
                        got_hello = true;
                    }
                    HostEvent::Input { event, .. } => {
                        assert!(matches!(event, rv_proto::InputEvent::Touch { .. }));
                        got_touch = true;
                    }
                    _ => {}
                }
            }
            for d in drain(&to_client) {
                w.send(Command::Datagram(d));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(sent_video && got_hello && got_touch, "hello={got_hello} touch={got_touch}");
        w.shutdown();
        let g = rec.events.lock().unwrap();
        assert!(g.contains(&Outgoing::Video { data: frame, pts_us: 1000, flags: 1 }));
        assert!(g.iter().any(|o| matches!(o, Outgoing::Audio { data, pts_us: 2000, codec: AUDIO_CODEC_PCM } if data.len() == 480 * 2 * 2)));
        assert!(g.iter().any(|o| matches!(o, Outgoing::State { state: 10, .. })));
        assert_eq!(g.last(), Some(&Outgoing::State { state: state::CLOSED, message: None }));
    }

    #[test]
    fn cursor_down_and_log_upload_up() {
        let (to_host, to_client) = (queue(), queue());
        let mut host = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 1),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        let rec = Rec::default();
        let mut w = spawn(MemIo::new(to_host.clone(), 0.0, 2), rec.clone(), cfg("654321")).unwrap();
        let log: Vec<u8> = (0..3000u32).map(|i| (i % 200) as u8).collect();
        let mut got: Vec<u8> = Vec::new();
        let mut got_last = false;
        let mut sent = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        let seen = |rec: &Rec| {
            let g = rec.events.lock().unwrap();
            g.contains(&Outgoing::CursorShape { w: 1, h: 1, hot_x: 0, hot_y: 0, rgba: vec![1, 2, 3, 4] })
                && g.contains(&Outgoing::CursorPos { x: 65535, y: 0, visible: true })
        };
        while Instant::now() < deadline && !(seen(&rec) && got_last) {
            for d in drain(&to_host) {
                host.handle_datagram(&d).unwrap();
            }
            while let Some(ev) = host.poll_event() {
                match ev {
                    HostEvent::Established { .. } => {
                        host.send_control(ControlMessage::CursorShape { w: 1, h: 1, hot_x: 0, hot_y: 0, rgba: vec![1, 2, 3, 4] }).unwrap();
                        host.send_control(ControlMessage::CursorPos { x: 65535, y: 0, visible: true }).unwrap();
                        w.send(Command::UploadLog { name: "tab.log".into(), data: log.clone() });
                        sent = true;
                    }
                    HostEvent::Control(ControlMessage::LogChunk { name, seq, last, data }) => {
                        assert_eq!(name, "tab.log");
                        assert_eq!(seq as usize * crate::glue::LOG_CHUNK_BYTES, got.len());
                        got.extend_from_slice(&data);
                        got_last = last;
                    }
                    _ => {}
                }
            }
            for d in drain(&to_client) {
                w.send(Command::Datagram(d));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        w.shutdown();
        assert!(sent && seen(&rec), "cursor events not delivered");
        assert!(got_last && got == log, "log upload incomplete: {} of {} bytes", got.len(), log.len());
    }

    #[test]
    fn request_log_and_quality_fps_bitrate_commands() {
        let (to_host, to_client) = (queue(), queue());
        let mut host = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 1),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        let rec = Rec::default();
        let mut w = spawn(MemIo::new(to_host.clone(), 0.0, 2), rec.clone(), cfg("654321")).unwrap();

        let mut received_updates: Vec<ControlMessage> = Vec::new();
        let mut sent_cmds = false;
        let expected_bitrate_q = kbps_to_quality(40_000);
        let deadline = Instant::now() + Duration::from_secs(15);

        let got_log_req = |rec: &Rec| {
            rec.events.lock().unwrap().contains(&Outgoing::State { state: state::LOG_REQUEST, message: None })
        };

        while Instant::now() < deadline && !(got_log_req(&rec) && received_updates.len() == 4) {
            for d in drain(&to_host) {
                host.handle_datagram(&d).unwrap();
            }
            while let Some(ev) = host.poll_event() {
                match ev {
                    HostEvent::Established { .. } => {
                        host.send_control(ControlMessage::RequestLog).unwrap();
                    }
                    HostEvent::Control(ControlMessage::Hello { .. }) if !sent_cmds => {
                        sent_cmds = true;
                        // 1. SetMaxFps before quality update -> uses default quality (85)
                        w.send(Command::SetMaxFps(60));
                        // 2. SetStreamQuality updates current quality to 50
                        w.send(Command::SetStreamQuality { quality: 50, width: 1920, height: 1080, fps: 90 });
                        // 3. Subsequent SetMaxFps preserves updated quality (50)
                        w.send(Command::SetMaxFps(120));
                        // 4. Bitrate mapping -> SetStreamQuality
                        w.send(Command::SetStreamQuality {
                            quality: expected_bitrate_q,
                            width: 0,
                            height: 0,
                            fps: 0,
                        });
                    }
                    HostEvent::Control(m @ ControlMessage::QualitySliderUpdate { .. }) => {
                        received_updates.push(m);
                    }
                    _ => {}
                }
            }
            for d in drain(&to_client) {
                w.send(Command::Datagram(d));
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        w.shutdown();
        assert!(got_log_req(&rec), "state::LOG_REQUEST (12) not emitted");
        assert_eq!(
            received_updates,
            vec![
                ControlMessage::QualitySliderUpdate { quality: 85, width: 0, height: 0, fps: 60 },
                ControlMessage::QualitySliderUpdate { quality: 50, width: 1920, height: 1080, fps: 90 },
                ControlMessage::QualitySliderUpdate { quality: 50, width: 0, height: 0, fps: 120 },
                ControlMessage::QualitySliderUpdate {
                    quality: expected_bitrate_q,
                    width: 0,
                    height: 0,
                    fps: 0,
                },
            ]
        );
    }

    #[test]
    fn feedback_stats_emitted_with_real_rtt_decode_us_and_kbps() {
        let (to_host, to_client) = (queue(), queue());
        let mut host = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 1),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        let rec = Rec::default();
        let mut w = spawn(MemIo::new(to_host.clone(), 0.0, 2), rec.clone(), cfg("654321")).unwrap();
        w.report_decode_us(4200);

        let payload: Vec<u8> = vec![0xAB; 2500];
        let mut established = false;
        let mut frame_id: u32 = 1;
        let mut last_frame_sent = Instant::now();
        let mut got_feedback: Option<(u32, u16, u32, u32)> = None;
        let deadline = Instant::now() + Duration::from_secs(6);

        while Instant::now() < deadline && got_feedback.is_none() {
            for d in drain(&to_host) {
                host.handle_datagram(&d).unwrap();
            }
            while let Some(ev) = host.poll_event() {
                match ev {
                    HostEvent::Established { .. } => {
                        established = true;
                        host.send_control(ControlMessage::DisplayConfigChange { w: 1280, h: 800, fps: 60 }).unwrap();
                    }
                    HostEvent::Control(ControlMessage::FeedbackStats {
                        rtt_us,
                        loss_permille,
                        recv_kbps,
                        decode_us,
                    }) if rtt_us > 0 && recv_kbps > 0 && decode_us == 4200 => {
                        got_feedback = Some((rtt_us, loss_permille, recv_kbps, decode_us));
                    }
                    _ => {}
                }
            }
            if established && last_frame_sent.elapsed() >= Duration::from_millis(100) {
                last_frame_sent = Instant::now();
                host.send_video_frame(frame_id, frame_id * 16_000, &payload, frame_id == 1).unwrap();
                frame_id += 1;
            }
            let out = drain(&to_client);
            if !out.is_empty() {
                // Simulate ~6 ms link delay so Ping/Pong yields a measurable non-zero RTT.
                if established {
                    std::thread::sleep(Duration::from_millis(6));
                }
                for d in out {
                    w.send(Command::Datagram(d));
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        w.shutdown();
        let (rtt_us, loss_permille, recv_kbps, decode_us) =
            got_feedback.expect("expected FeedbackStats with non-zero rtt_us, recv_kbps, and decode_us=4200");
        assert!(rtt_us >= 5_000, "expected rtt_us >= 5000, got {rtt_us}");
        assert_eq!(loss_permille, 0);
        assert!(recv_kbps > 0);
        assert_eq!(decode_us, 4200);

        let stats = rec.stats.lock().unwrap();
        assert!(
            stats.iter().any(|&(rtt_ms, kbps, _loss)| rtt_ms >= 5.0 && kbps > 0),
            "expected sink.stats to receive real RTT and kbps, got {stats:?}"
        );
    }

    #[test]
    fn reliable_worker_reconnects_immediately_on_host_reset_hint() {
        let (to_host, to_client) = (queue(), queue());
        let mut host = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 1),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        host.set_reliable(true);

        let rec = Rec::default();
        let mut w = spawn_reliable(MemIo::new(to_host.clone(), 0.0, 2), rec.clone(), cfg("654321")).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !host.is_established() {
            for d in drain(&to_host) {
                let _ = host.handle_datagram(&d);
            }
            for d in drain(&to_client) {
                w.send(Command::Datagram(d));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(host.is_established(), "initial reliable handshake failed");

        // Replace host with a fresh idle reliable host (simulating host restart on USB).
        let mut host2 = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 3),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        host2.set_reliable(true);

        let start = Instant::now();
        // Trigger stale encrypted traffic from client -> host2 replies HS_STEP_RESET -> instant reconnect.
        w.send(Command::Input(UiInput::Sas));
        let reconnect_deadline = start + Duration::from_secs(2);
        while Instant::now() < reconnect_deadline && !host2.is_established() {
            for d in drain(&to_host) {
                let _ = host2.handle_datagram(&d);
            }
            for d in drain(&to_client) {
                w.send(Command::Datagram(d));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            host2.is_established(),
            "reliable worker failed to recover via HS_STEP_RESET within 2s"
        );
        w.shutdown();
    }

    #[test]
    fn shutdown_does_not_stall_when_disconnected_with_queued_log() {
        let rec = Rec::default();
        let mut w = spawn_reliable(MemIo::new(queue(), 0.0, 1), rec, cfg("654321")).unwrap();
        w.send(Command::UploadLog {
            name: "big.log".into(),
            data: vec![b'x'; 256 * 1024],
        });
        let t0 = Instant::now();
        w.shutdown();
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "disconnected shutdown stalled for {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn worker_enforces_video_config_epoch_gating_and_recycles_buffers() {
        let (to_host, to_client) = (queue(), queue());
        let mut host = HostSession::new(
            MemIo::new(to_client.clone(), 0.0, 1),
            Keypair::generate().unwrap(),
            "654321",
            USB_HOST_ID,
        )
        .unwrap();
        let rec = Rec::default();
        let mut w = spawn(MemIo::new(to_host.clone(), 0.0, 2), rec.clone(), cfg("654321")).unwrap();

        let idr_frame = vec![0xAA; 3000];
        let p_frame = vec![0xBB; 2000];
        let idr2_frame = vec![0xCC; 3500];
        let mut stage = 0u8;
        let mut got_idr_req = false;
        let deadline = Instant::now() + Duration::from_secs(10);

        while Instant::now() < deadline && stage < 3 {
            for d in drain(&to_host) {
                let _ = host.handle_datagram(&d);
            }
            while let Some(ev) = host.poll_event() {
                match ev {
                    HostEvent::Established { .. } => {
                        host.set_codec(rv_proto::codec_flags::CODEC_H265);
                        host.send_control(ControlMessage::StreamConfig {
                            codec: rv_proto::codec_flags::CODEC_H265,
                            width: 2800,
                            height: 1752,
                            fps: 120,
                            bitrate_kbps: 80_000,
                        })
                        .unwrap();
                        host.send_video_frame(0, 100, &idr_frame, true).unwrap();
                        stage = 1;
                    }
                    HostEvent::Control(ControlMessage::RequestIdr) if stage == 2 => {
                        got_idr_req = true;
                        host.send_video_frame(1, 300, &idr2_frame, true).unwrap();
                    }
                    _ => {}
                }
            }
            for d in drain(&to_client) {
                let mut pooled = w.take_datagram_buf(d.len());
                pooled.copy_from_slice(&d);
                w.send(Command::Datagram(pooled));
            }
            if stage == 1 {
                let v_count = rec
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, Outgoing::Video { .. }))
                    .count();
                if v_count == 1 {
                    // Change StreamConfig -> send a non-key P-frame first -> must be gated & trigger RequestIdr.
                    host.set_codec(rv_proto::codec_flags::CODEC_H264);
                    host.send_control(ControlMessage::StreamConfig {
                        codec: rv_proto::codec_flags::CODEC_H264,
                        width: 1280,
                        height: 800,
                        fps: 60,
                        bitrate_kbps: 20_000,
                    })
                    .unwrap();
                    host.send_video_frame(0, 200, &p_frame, false).unwrap();
                    stage = 2;
                }
            } else if stage == 2 && got_idr_req {
                let v_count = rec
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, Outgoing::Video { .. }))
                    .count();
                if v_count == 2 {
                    stage = 3;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(stage, 3, "failed to complete epoch gating cycle (got_idr_req={got_idr_req})");
        assert!(!w.rx_pool().lock().unwrap().is_empty(), "expected rx_pool to hold recycled datagram buffers");
        w.shutdown();

        let videos: Vec<(Vec<u8>, i64, i32)> = rec
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Outgoing::Video { data, pts_us, flags } => Some((data.clone(), *pts_us, *flags)),
                _ => None,
            })
            .collect();
        assert_eq!(videos.len(), 2, "P-frame before IDR must be gated out");
        assert_eq!(videos[0], (idr_frame, 100, 1));
        assert_eq!(videos[1], (idr2_frame, 300, 1));
    }
}

