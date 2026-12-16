use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rv_crypto::{derive_psk, HandshakeKind, Initiator, Keypair, Psk};
use rv_proto::{
    codec_flags, AudioPacket, ControlMessage, ControlPacket, InputEvent, MicConfig, MicState,
    MicTelemetry, Packet, VideoPacket,
};
use rv_transport::fec::{FrameReassembler, Shard};

use crate::channel::Channel;
use crate::{
    hs_packet, hs_parse, DatagramIo, Result, SessionError, HS_STEP_RESET, IDLE_TIMEOUT,
    KEEPALIVE_INTERVAL, PING_INTERVAL, PROLOGUE, USB_IDLE_TIMEOUT,
};

/// Ignore RTT samples larger than 10 seconds as outliers.
const MAX_RTT_SAMPLE_US: u64 = 10_000_000;
/// EWMA smoothing factor for RTT samples (first sample is taken exact).
const RTT_EWMA_ALPHA: f64 = 0.25;
/// Sliding window of recent frame outcomes used for `loss_permille()`.
const LOSS_WINDOW: usize = 100;
/// First / maximum delay between loss-driven `RequestIdr`s on unreliable (LAN UDP) links
/// (150-250ms range at start, backing off to 2 s while loss persists).
const IDR_BACKOFF_MIN: Duration = Duration::from_millis(200);
const IDR_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// Requests spaced further apart than this start again at `IDR_BACKOFF_MIN`.
const IDR_BACKOFF_RESET: Duration = Duration::from_secs(4);
/// Reliable (USB) links: loss-driven requests start at 250 ms spacing and back off to 1 s.
const IDR_BACKOFF_MIN_RELIABLE: Duration = Duration::from_millis(250);
const IDR_BACKOFF_MAX_RELIABLE: Duration = Duration::from_secs(1);
/// An IDR was requested and no key frame has arrived this long afterwards (the request or the key frame was
/// lost, or the host coalesced it): ask again (still subject to the backoff above).
const IDR_REREQUEST_AFTER: Duration = Duration::from_millis(200);
const IDR_REREQUEST_AFTER_RELIABLE: Duration = Duration::from_millis(700);
/// msg3 is re-sent (UDP, no ack) this many times, this far apart, until the host answers.
const MSG3_RESENDS: u8 = 3;
const MSG3_RESEND_INTERVAL: Duration = Duration::from_millis(300);

/// Lock-free video-stream health counters, shared with the app layer (HUD / benchmark / logs).
/// Every way a frame can fail to reach the decoder in order is counted here.
#[derive(Debug, Default)]
pub struct VideoHealth {
    /// Frames delivered to the decoder.
    pub frames: AtomicU64,
    pub keyframes: AtomicU64,
    /// Frame-id jumps on a delta frame (the host dropped a frame, or every shard of it was lost).
    pub gaps: AtomicU64,
    /// Frame ids missing in those jumps.
    pub missing_frames: AtomicU64,
    /// Frames that completed after a newer one was already delivered (reordering): dropped, never decoded.
    pub late_dropped: AtomicU64,
    /// Reassembled frames whose length prefix was wrong.
    pub corrupt: AtomicU64,
    /// Frames evicted from the reassembler (shards never completed in time).
    pub evicted: AtomicU64,
    /// `RequestIdr` sent / of which re-sent because no key frame answered.
    pub idr_sent: AtomicU64,
    pub idr_resent: AtomicU64,
}

impl VideoHealth {
    /// `"<frames> <keyframes> <gaps> <missing> <late> <corrupt> <evicted> <idr_sent> <idr_resent>"`.
    pub fn format_wire(&self) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "{} {} {} {} {} {} {} {} {}",
            g(&self.frames),
            g(&self.keyframes),
            g(&self.gaps),
            g(&self.missing_frames),
            g(&self.late_dropped),
            g(&self.corrupt),
            g(&self.evicted),
            g(&self.idr_sent),
            g(&self.idr_resent)
        )
    }
}

/// A fully reassembled video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_id: u32,
    pub capture_ts_us: u32,
    pub keyframe: bool,
    pub codec: u8,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    Established { host_static: [u8; 32] },
    Frame(Frame),
    Audio(AudioPacket),
    Control(ControlMessage),
    MicConfig(MicConfig),
    MicTelemetry(MicTelemetry),
    /// No authenticated packet for [`crate::IDLE_TIMEOUT`] (detected in `tick`),
    /// or `start()` was called again. Call `start()` to reconnect.
    Disconnected,
}

enum State {
    Idle,
    WaitMsg2 {
        initiator: Box<Initiator>,
        m1: Vec<u8>,
    },
    Established(Box<Channel>),
}

/// Client (Noise initiator, video receiver).
pub struct ClientSession<I: DatagramIo> {
    io: I,
    keypair: Keypair,
    psk: Psk,
    reliable: bool,
    state: State,
    events: VecDeque<ClientEvent>,
    reasm: FrameReassembler,
    meta: HashMap<u32, (u32, u8)>,
    epoch: Instant,
    last_rx: Instant,
    last_tx: Instant,
    last_ping: Instant,
    rtt_ewma_us: Option<f64>,
    last_evicted: u64,
    frame_outcomes: VecDeque<bool>,
    /// Highest completed frame id (gap detection).
    last_frame_id: Option<u32>,
    /// Strict `VideoConfig -> IDR` and gap-recovery gate: drop dependent P-frames until an `is_key` frame arrives.
    await_key: bool,
    /// True once a `RequestIdr` was sent for a non-key frame arriving before IDR in the current config epoch.
    config_idr_requested: bool,
    /// Current `(codec, width, height)` from `ControlMessage::StreamConfig`.
    active_stream_config: Option<(u8, u16, u16)>,
    /// Last full `ControlMessage::StreamConfig` received (to deduplicate UDP retransmissions).
    last_stream_config: Option<ControlMessage>,
    /// Fallback display size for legacy hosts that only send `DisplayConfigChange`.
    active_display_size: Option<(u16, u16)>,
    /// A frame was lost/evicted/gated and no key frame has arrived since: ask for an IDR.
    idr_pending: bool,
    idr_backoff: Duration,
    last_idr_req: Option<Instant>,
    idr_requests: u64,
    /// A `RequestIdr` went out (or a config change expects an IDR) and no key frame has arrived since.
    idr_outstanding: bool,
    health: Arc<VideoHealth>,
    /// msg3 datagram kept for re-sending until the host sends something authenticated:
    /// (datagram, resends done, last send).
    m3_resend: Option<(Vec<u8>, u8, Instant)>,
}

impl<I: DatagramIo> ClientSession<I> {
    pub fn new(io: I, keypair: Keypair, otp: &str, host_id: &[u8]) -> Result<Self> {
        let now = Instant::now();
        Ok(Self {
            io,
            keypair,
            psk: derive_psk(otp, host_id)?,
            reliable: false,
            state: State::Idle,
            events: VecDeque::new(),
            reasm: FrameReassembler::new(Duration::from_millis(250)),
            meta: HashMap::new(),
            epoch: now,
            last_rx: now,
            last_tx: now,
            last_ping: now,
            rtt_ewma_us: None,
            last_evicted: 0,
            frame_outcomes: VecDeque::with_capacity(LOSS_WINDOW),
            last_frame_id: None,
            await_key: true,
            config_idr_requested: false,
            active_stream_config: None,
            last_stream_config: None,
            active_display_size: None,
            idr_pending: false,
            idr_backoff: IDR_BACKOFF_MIN,
            last_idr_req: None,
            idr_requests: 0,
            idr_outstanding: false,
            health: Arc::new(VideoHealth::default()),
            m3_resend: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn idr_pending_for_test(&mut self) {
        self.idr_pending = true;
    }

    /// Return a delivered frame's `data` buffer to the reassembler pool for zero-alloc reuse.
    pub fn recycle_frame_buf(&mut self, buf: Vec<u8>) {
        self.reasm.recycle_buffer(buf);
    }

    /// Number of loss-driven IDR requests sent so far (diagnostics).
    pub fn idr_requests(&self) -> u64 {
        self.idr_requests
    }

    /// Shared video-stream health counters (see [`VideoHealth`]).
    pub fn health(&self) -> Arc<VideoHealth> {
        Arc::clone(&self.health)
    }

    fn backoff_bounds(&self) -> (Duration, Duration) {
        if self.reliable {
            (IDR_BACKOFF_MIN_RELIABLE, IDR_BACKOFF_MAX_RELIABLE)
        } else {
            (IDR_BACKOFF_MIN, IDR_BACKOFF_MAX)
        }
    }

    fn rerequest_delay(&self) -> Duration {
        if self.reliable {
            IDR_REREQUEST_AFTER_RELIABLE
        } else {
            IDR_REREQUEST_AFTER
        }
    }

    /// Ask the host for a key frame because a frame was lost / dropped / reordered / gated (rate limited
    /// with backoff; <= 4 per second on USB, starting at 200ms on Wi-Fi). Also on reliable links: the pipe
    /// itself never loses bytes, but the host (full channel, encoder skip) or the decoder side can still
    /// drop a frame, and a P chain with a hole shows as a frozen / corrupted block until the next IDR.
    fn maybe_request_idr(&mut self, now: Instant) {
        if !self.is_established() {
            return;
        }
        let rerequest_after = self.rerequest_delay();
        // The request, or the key frame that answers it, can be lost or coalesced: keep asking until one arrives.
        if self.idr_outstanding
            && !self.idr_pending
            && self.last_idr_req.is_some_and(|t| now.saturating_duration_since(t) >= rerequest_after)
        {
            self.idr_pending = true;
            self.health.idr_resent.fetch_add(1, Ordering::Relaxed);
        }
        if !self.idr_pending {
            return;
        }
        let (bmin, bmax) = self.backoff_bounds();
        if let Some(t) = self.last_idr_req {
            let since = now.saturating_duration_since(t);
            let eff = self.idr_backoff.clamp(bmin, bmax);
            if since < eff {
                return;
            }
            self.idr_backoff = if since > IDR_BACKOFF_RESET { bmin } else { (eff * 2).min(bmax) };
        }
        if self.send_control_at(ControlMessage::RequestIdr, now).is_ok() {
            self.idr_pending = false;
            self.idr_outstanding = true;
            self.config_idr_requested = true;
            self.last_idr_req = Some(now);
            self.idr_requests += 1;
            self.health.idr_sent.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ensure an IDR is requested if one is not already in flight (used by worker JNI boundary guard).
    pub fn ensure_idr_requested(&mut self, now: Instant) {
        if !self.idr_outstanding {
            self.idr_pending = true;
        }
        self.maybe_request_idr(now);
    }

    /// Mark whether this session runs over a reliable point-to-point link
    /// (e.g. USB AOA / ADB) rather than untrusted LAN UDP. Enables fast
    /// [`USB_IDLE_TIMEOUT`] and honoring host-to-client [`HS_STEP_RESET`] hints.
    pub fn set_reliable(&mut self, reliable: bool) {
        self.reliable = reliable;
        self.idr_backoff = self.backoff_bounds().0;
    }

    pub fn is_established(&self) -> bool {
        matches!(self.state, State::Established(_))
    }

    pub fn io_mut(&mut self) -> &mut I {
        &mut self.io
    }

    pub fn poll_event(&mut self) -> Option<ClientEvent> {
        self.events.pop_front()
    }

    /// Frames dropped because shards never completed in time.
    pub fn evicted_frames(&self) -> u64 {
        self.reasm.evicted_frames()
    }

    /// Smoothed RTT estimate in microseconds from Ping/Pong probes, or `None`
    /// until the first valid `Pong` is received.
    pub fn rtt_us(&self) -> Option<u32> {
        self.rtt_ewma_us.map(|v| v.round() as u32)
    }

    /// Observed frame loss rate in permille (`0..=1000`) over recent frames.
    pub fn loss_permille(&self) -> u16 {
        let total = self.frame_outcomes.len();
        if total == 0 {
            return 0;
        }
        let lost = self.frame_outcomes.iter().filter(|&&ok| !ok).count();
        ((lost * 1000) / total).min(1000) as u16
    }

    /// Send handshake message 1 (call again to retransmit).
    pub fn start(&mut self) -> Result<()> {
        if let State::WaitMsg2 { m1, .. } = &self.state {
            self.io.send(&hs_packet(1, 0, m1));
            return Ok(());
        }
        if self.is_established() {
            self.drop_session();
        }
        let mut i = Initiator::new(
            HandshakeKind::XxPsk3,
            &self.keypair,
            None,
            Some(&self.psk),
            PROLOGUE,
        )?;
        let m1 = i.write_message(&[])?;
        self.io.send(&hs_packet(1, 0, &m1));
        self.state = State::WaitMsg2 {
            initiator: Box::new(i),
            m1,
        };
        Ok(())
    }

    fn drop_session(&mut self) {
        self.state = State::Idle;
        self.reasm = FrameReassembler::new(Duration::from_millis(250));
        self.meta.clear();
        self.rtt_ewma_us = None;
        self.last_evicted = 0;
        self.frame_outcomes.clear();
        self.last_frame_id = None;
        self.await_key = true;
        self.config_idr_requested = false;
        self.active_stream_config = None;
        self.last_stream_config = None;
        self.active_display_size = None;
        self.idr_pending = false;
        self.idr_outstanding = false;
        self.idr_backoff = self.backoff_bounds().0;
        self.last_idr_req = None;
        self.m3_resend = None;
        self.events.push_back(ClientEvent::Disconnected);
    }

    fn record_frame_outcome(&mut self, completed: bool) {
        if self.frame_outcomes.len() == LOSS_WINDOW {
            self.frame_outcomes.pop_front();
        }
        self.frame_outcomes.push_back(completed);
    }

    fn sync_evicted(&mut self) {
        let evicted = self.reasm.evicted_frames();
        let delta = evicted.saturating_sub(self.last_evicted);
        self.last_evicted = evicted;
        for _ in 0..delta.min(LOSS_WINDOW as u64) {
            self.record_frame_outcome(false);
        }
        if delta > 0 {
            self.await_key = true;
            self.idr_pending = true;
            self.health.evicted.fetch_add(delta, Ordering::Relaxed);
        }
    }

    fn on_pong(&mut self, ts_us: u64, now: Instant) {
        let now_us = now.saturating_duration_since(self.epoch).as_micros() as u64;
        let sample = now_us.saturating_sub(ts_us);
        if sample > MAX_RTT_SAMPLE_US {
            return;
        }
        let sample_f = sample as f64;
        self.rtt_ewma_us = Some(match self.rtt_ewma_us {
            None => sample_f,
            Some(prev) => prev * (1.0 - RTT_EWMA_ALPHA) + sample_f * RTT_EWMA_ALPHA,
        });
    }

    /// Drop stale partially received frames, send periodic RTT pings and
    /// keepalives, and detect a dead host ([`ClientEvent::Disconnected`] after
    /// [`IDLE_TIMEOUT`] or [`USB_IDLE_TIMEOUT`] on reliable links); call every ~100 ms.
    pub fn tick(&mut self, now: Instant) {
        if self.is_established() {
            let idle_timeout = if self.reliable {
                USB_IDLE_TIMEOUT
            } else {
                IDLE_TIMEOUT
            };
            if now.saturating_duration_since(self.last_rx) >= idle_timeout {
                self.drop_session();
                return;
            }
            if now.saturating_duration_since(self.last_ping) >= PING_INTERVAL {
                let ts_us = now.saturating_duration_since(self.epoch).as_micros() as u64;
                if self
                    .send_control_at(ControlMessage::Ping { ts_us }, now)
                    .is_ok()
                {
                    self.last_ping = now;
                }
            } else if now.saturating_duration_since(self.last_tx) >= KEEPALIVE_INTERVAL {
                let _ = self.send_control_at(ControlMessage::Keepalive, now);
            }
        }
        self.reasm.evict_expired(now);
        self.sync_evicted();
        if self.reasm.pending_frames() == 0 {
            self.meta.clear();
        }
        self.maybe_request_idr(now);
        if let Some((dg, n, last)) = &mut self.m3_resend {
            if *n < MSG3_RESENDS && now.saturating_duration_since(*last) >= MSG3_RESEND_INTERVAL {
                self.io.send(dg);
                *n += 1;
                *last = now;
            }
        }
    }

    pub fn handle_datagram(&mut self, data: &[u8]) -> Result<()> {
        self.handle_datagram_at(data, Instant::now())
    }

    pub fn handle_datagram_at(&mut self, data: &[u8], now: Instant) -> Result<()> {
        if data.first() == Some(&crate::HS_MAGIC) {
            return self.handle_handshake(data, now);
        }
        let State::Established(ch) = &mut self.state else {
            return Err(SessionError::NotEstablished);
        };
        let pkt = ch.open(data)?;
        self.last_rx = now;
        self.m3_resend = None; // the host answered: msg3 arrived
        match pkt {
            Packet::Video(vp) => self.on_video(vp, now),
            Packet::Control(ControlPacket {
                message: ControlMessage::Keepalive,
                ..
            }) => {}
            Packet::Control(ControlPacket {
                message: ControlMessage::Pong { ts_us },
                ..
            }) => self.on_pong(ts_us, now),
            Packet::Control(ControlPacket {
                message: ControlMessage::MicConfig(cfg),
                ..
            }) => self.events.push_back(ClientEvent::MicConfig(cfg)),
            Packet::Control(ControlPacket {
                message: ControlMessage::MicTelemetry(telem),
                ..
            }) => self.events.push_back(ClientEvent::MicTelemetry(telem)),
            Packet::Control(c) => self.on_control(c.message, now),
            Packet::Audio(a) => self.events.push_back(ClientEvent::Audio(a)),
            _ => {}
        }
        Ok(())
    }

    fn on_control(&mut self, msg: ControlMessage, now: Instant) {
        match &msg {
            ControlMessage::StreamConfig { codec, width, height, .. } => {
                if self.last_stream_config.as_ref() == Some(&msg) {
                    // Exact duplicate UDP retransmission: already processed.
                    return;
                }
                self.last_stream_config = Some(msg.clone());
                let key = (*codec, *width, *height);
                if self.active_stream_config != Some(key) {
                    self.active_stream_config = Some(key);
                    self.reasm.reset_epoch();
                    self.meta.clear();
                    self.last_frame_id = None;
                    self.await_key = true;
                    self.config_idr_requested = false;
                    self.idr_pending = false;
                    self.idr_outstanding = true;
                    self.idr_backoff = self.backoff_bounds().0;
                    self.last_idr_req = Some(now);
                }
            }
            ControlMessage::DisplayConfigChange { w, h, .. } => {
                if self.active_stream_config.is_none() && self.active_display_size != Some((*w, *h)) {
                    self.active_display_size = Some((*w, *h));
                    self.reasm.reset_epoch();
                    self.meta.clear();
                    self.last_frame_id = None;
                    self.await_key = true;
                }
            }
            _ => {}
        }
        self.events.push_back(ClientEvent::Control(msg));
    }

    fn on_video(&mut self, vp: VideoPacket, now: Instant) {
        let (k, m) = (vp.data_k, vp.parity_m);
        let (id, ts, flags) = (vp.frame_id, vp.capture_ts_us, vp.codec_flags);
        let vp_codec = flags & codec_flags::CODEC_MASK;
        if let Some((cfg_codec, _, _)) = self.active_stream_config {
            if vp_codec != 0 && vp_codec != cfg_codec {
                // Stale shard from a previous StreamConfig epoch, or a new StreamConfig
                // packet was dropped on UDP: gate P-frames and request recovery.
                self.await_key = true;
                self.idr_pending = true;
                self.maybe_request_idr(now);
                return;
            }
        }
        self.meta.entry(id).or_insert((ts, flags));
        // frame_len = padded size; the real length is the 4-byte prefix.
        let shard = Shard {
            frame_id: id,
            k,
            m,
            block: vp.block_idx,
            blocks: vp.block_count,
            index: vp.shard_idx,
            // Unknown here: the real length is the 4-byte prefix in the data.
            frame_len: u32::MAX,
            data: vp.payload,
        };
        let frame = self.reasm.push(shard, now);
        self.sync_evicted();
        if let Some(mut buf) = frame {
            let (ts, flags) = self.meta.remove(&id).unwrap_or((ts, flags));
            if self.meta.len() > 512 {
                self.meta.clear();
            }
            let len = if buf.len() >= 4 {
                u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize
            } else {
                usize::MAX
            };
            if buf.len() < 4 || len > buf.len() - 4 {
                // A frame that cannot be decoded is a hole in the P chain like any other lost frame.
                self.record_frame_outcome(false);
                self.health.corrupt.fetch_add(1, Ordering::Relaxed);
                self.await_key = true;
                self.idr_pending = true;
                self.maybe_request_idr(now);
                self.reasm.recycle_buffer(buf);
                return;
            }
            let keyframe = flags & codec_flags::FLAG_KEYFRAME != 0;
            // Frame-id gap (every shard of a frame lost, or the host dropped one) = broken P chain.
            if let Some(last) = self.last_frame_id {
                let d = id.wrapping_sub(last);
                if d == 0 || d >= 0x8000_0000 {
                    // Completed after a newer frame was already handed to the decoder (reordering, or a
                    // restarted frame counter). Feeding it now would reference the wrong picture: drop it and
                    // resync with an IDR. A key frame is always accepted (it also re-bases the counter).
                    if !keyframe {
                        self.health.late_dropped.fetch_add(1, Ordering::Relaxed);
                        self.record_frame_outcome(false);
                        self.await_key = true;
                        self.idr_pending = true;
                        self.maybe_request_idr(now);
                        self.reasm.recycle_buffer(buf);
                        return;
                    }
                    self.last_frame_id = Some(id);
                } else {
                    if d > 1 && !keyframe {
                        if !self.await_key {
                            self.health.gaps.fetch_add(1, Ordering::Relaxed);
                            self.health.missing_frames.fetch_add(u64::from(d - 1), Ordering::Relaxed);
                            self.record_frame_outcome(false);
                        }
                        self.last_frame_id = Some(id);
                        self.await_key = true;
                        self.idr_pending = true;
                        self.maybe_request_idr(now);
                        self.reasm.recycle_buffer(buf);
                        return;
                    }
                    self.last_frame_id = Some(id);
                }
            } else {
                self.last_frame_id = Some(id);
            }

            if self.await_key && !keyframe {
                // Waiting for IDR (initial connect, VideoConfig change, or after loss): gate P-frame
                // and auto-trigger RequestIdr if a non-key frame arrived first.
                if !self.config_idr_requested {
                    self.config_idr_requested = true;
                    self.last_idr_req = None;
                    self.idr_pending = true;
                } else if !self.idr_outstanding {
                    self.idr_pending = true;
                }
                self.maybe_request_idr(now);
                self.reasm.recycle_buffer(buf);
                return;
            }

            self.record_frame_outcome(true);
            self.health.frames.fetch_add(1, Ordering::Relaxed);
            if keyframe {
                // Recovered: older losses and config gates are satisfied by this key frame.
                self.await_key = false;
                self.config_idr_requested = true;
                self.idr_pending = false;
                self.idr_outstanding = false;
                self.idr_backoff = self.backoff_bounds().0;
                self.health.keyframes.fetch_add(1, Ordering::Relaxed);
            }
            // Strip the length prefix in place (one memmove, no second allocation + copy).
            buf.copy_within(4..4 + len, 0);
            buf.truncate(len);
            self.events.push_back(ClientEvent::Frame(Frame {
                frame_id: id,
                capture_ts_us: ts,
                keyframe,
                codec: vp_codec,
                data: buf,
            }));
        }
    }

    fn handle_handshake(&mut self, data: &[u8], now: Instant) -> Result<()> {
        let (step, sid, msg) = hs_parse(data)?;
        if step == HS_STEP_RESET {
            if self.reliable && self.is_established() {
                self.drop_session();
            }
            return Ok(());
        }
        if step != 2 {
            return Err(SessionError::Handshake("unexpected step"));
        }
        // A stray msg2 (e.g. answer to someone else's msg1) must not kill a live session.
        if !matches!(self.state, State::WaitMsg2 { .. }) {
            return Err(SessionError::Handshake("unexpected msg2"));
        }
        if sid == 0 {
            return Err(SessionError::SessionId);
        }
        let State::WaitMsg2 { initiator, .. } = std::mem::replace(&mut self.state, State::Idle)
        else {
            return Err(SessionError::Handshake("unexpected msg2"));
        };
        let mut i = *initiator;
        let payload = i.read_message(msg)?;
        if payload.as_slice() != sid.to_be_bytes() {
            return Err(SessionError::SessionId);
        }
        let m3 = i.write_message(&[])?;
        let m3_dg = hs_packet(3, sid, &m3);
        self.io.send(&m3_dg);
        if !self.reliable {
            self.m3_resend = Some((m3_dg, 0, now));
        }
        let session = i.finish()?;
        let host_static = session
            .remote_static()
            .ok_or(SessionError::Handshake("no host key"))?;
        self.state = State::Established(Box::new(Channel::new(session, sid)));
        self.last_rx = now;
        self.last_tx = now;
        self.last_ping = now;
        self.rtt_ewma_us = None;
        self.last_evicted = 0;
        self.frame_outcomes.clear();
        self.last_frame_id = None;
        self.await_key = true;
        self.config_idr_requested = false;
        self.active_stream_config = None;
        self.last_stream_config = None;
        self.active_display_size = None;
        self.idr_pending = false;
        self.idr_outstanding = false;
        self.idr_backoff = self.backoff_bounds().0;
        self.last_idr_req = None;
        self.events
            .push_back(ClientEvent::Established { host_static });
        Ok(())
    }

    pub fn send_input(&mut self, event: InputEvent) -> Result<()> {
        let State::Established(ch) = &mut self.state else {
            return Err(SessionError::NotEstablished);
        };
        ch.send_input(event, &mut self.io)?;
        self.last_tx = Instant::now();
        Ok(())
    }

    /// Seal and send one uplink microphone audio frame (client -> host).
    pub fn send_audio(&mut self, pkt: &AudioPacket) -> Result<()> {
        let State::Established(ch) = &mut self.state else {
            return Err(SessionError::NotEstablished);
        };
        ch.send_packet(&Packet::Audio(pkt.clone()), &mut self.io)?;
        self.last_tx = Instant::now();
        Ok(())
    }

    /// Send a virtual microphone state report (`MicState`) to the host.
    pub fn send_mic_state(&mut self, state: &MicState) -> Result<()> {
        self.send_control(ControlMessage::MicState(state.clone()))
    }

    pub fn send_control(&mut self, msg: ControlMessage) -> Result<()> {
        self.send_control_at(msg, Instant::now())
    }

    fn send_control_at(&mut self, msg: ControlMessage, now: Instant) -> Result<()> {
        let State::Established(ch) = &mut self.state else {
            return Err(SessionError::NotEstablished);
        };
        ch.send_control(msg, &mut self.io)?;
        self.last_tx = now;
        Ok(())
    }

    /// Explicit key-frame request (e.g. the decoder's wait-for-IDR). Counts as the outstanding request, so the
    /// loss-driven path does not send a second one right behind it, and is re-asked if no key frame answers.
    pub fn request_idr(&mut self) -> Result<()> {
        self.request_idr_at(Instant::now())
    }

    /// Like [`Self::request_idr`] with an explicit timestamp (tests).
    pub fn request_idr_at(&mut self, now: Instant) -> Result<()> {
        self.send_control_at(ControlMessage::RequestIdr, now)?;
        self.idr_backoff = self.backoff_bounds().0;
        self.idr_pending = false;
        self.idr_outstanding = true;
        self.config_idr_requested = true;
        self.last_idr_req = Some(now);
        self.health.idr_sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
