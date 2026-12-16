//! `--both`: USB (AOA / adb) and Wi-Fi/LAN served AT THE SAME TIME (ADR-0008).
//!
//! One capture + encode pipeline (`video_thread`, `audio_thread`, `cursor_thread`, unchanged) is
//! fanned out by the single session thread to up to two clients: one USB/adb client and one LAN
//! client, each with its own `HostSession` (own Noise keys, own FEC: LAN gets parity, USB none).
//! Input from either client goes to the shared injector. Slot rules:
//!
//! * the LAN slot always exists (UDP socket + discovery beacon stay up, a new PIN session is created
//!   as soon as the previous Wi-Fi client leaves);
//! * the USB slot is filled by `usb_opener_thread` (opening AOA blocks for seconds, so it must not
//!   run on the session thread); a broken USB link only frees the USB slot (sticky re-probe), the
//!   Wi-Fi client keeps streaming undisturbed;
//! * shared encoder settings are derived from all established clients by `sync_shared`
//!   (lower quality wins, HEVC only if everybody decodes it, size follows the primary = USB client).
//!
//! Single-transport modes (`--usb`, `--lan`, `--adb`, auto) keep using `run_session` in `engine.rs`.

use super::lanpace::{FecCtl, RateCtl};
use super::*;

/// Minimum spacing between key frames granted to LAN `RequestIdr`s (loss storms must not trigger an
/// IDR storm: IDRs are the biggest bursts and cause more loss). Value = `mono_ms()` of the last grant.
static LAST_IDR_GRANT_MS: AtomicU64 = AtomicU64::new(0);
const IDR_COALESCE_MS: u64 = 250;
/// Same for reliable (USB) clients: they ask at most ~4 times a second and the link has no loss storms,
/// so only a flood is merged.
const IDR_COALESCE_RELIABLE_MS: u64 = 120;
/// `mono_ms()` at which a coalesced `RequestIdr` is granted after all (0 = none). A request that arrives right
/// after a key frame was granted may describe a loss that happened AFTER that key frame was encoded, and the
/// client asks only once per loss: swallowing it would leave the picture corrupted until the next IDR.
static DEFERRED_IDR_AT_MS: AtomicU64 = AtomicU64::new(0);
/// With a Wi-Fi client streaming and no key frame for this long, force one (cheap on LAN; heals
/// anything the client could not detect, e.g. a fully lost frame while the screen is static).
const LAN_SAFETY_IDR: Duration = Duration::from_secs(5);
/// If an unestablished AOA link receives 0 bytes for this long, arm ADB reverse in the background
/// so Android's 3.5 s fallback switches seamlessly without a 2 s `WSAECONNREFUSED` drop.
const AOA_SILENT_THRESHOLD: Duration = Duration::from_secs(2);
/// An accepted ADB TCP connection that stays silent (0 bytes, no handshake) for 10 s is a dead probe.
const ADB_HANDSHAKE_STALE_TIMEOUT: Duration = Duration::from_secs(10);
/// Responsiveness grace before a quiet established slot yields arbitration to an active peer.
const USB_RESPONSIVE_GRACE: Duration = Duration::from_millis(2000);
const LAN_RESPONSIVE_GRACE: Duration = Duration::from_millis(3500);

/// What a client said in `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HelloInfo {
    hevc: bool,
    max_w: u32,
    max_h: u32,
    max_fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClientArbitrationInput {
    is_usb: bool,
    established: bool,
    paused: bool,
    responsive: bool,
    hello: Option<HelloInfo>,
    quality: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArbitratedStream {
    ready: bool,
    all_paused: bool,
    hevc: Option<bool>,
    max_w: u32,
    max_h: u32,
    max_fps: u32,
    quality: Option<u8>,
}

/// Pure multi-client arbitration: derives shared encoder inputs from live slots while ensuring
/// unestablished, dead/unresponsive, or background-paused slots NEVER drag an active 120 Hz HEVC
/// client down to a stale 60 Hz / H.264 default.
fn arbitrate_clients(clients: &[ClientArbitrationInput]) -> ArbitratedStream {
    let est: Vec<&ClientArbitrationInput> = clients.iter().filter(|c| c.established).collect();
    let ready = !est.is_empty();
    let all_paused = ready && est.iter().all(|c| c.paused);
    if !ready {
        return ArbitratedStream {
            ready: false,
            all_paused: false,
            hevc: None,
            max_w: 0,
            max_h: 0,
            max_fps: 0,
            quality: None,
        };
    }

    // Tiered preference for active arbitration participants:
    // 1. Active (unpaused) AND responsive with Hello
    // 2. Active (unpaused) with Hello
    // 3. Any established client with Hello
    let mut active_hello: Vec<&ClientArbitrationInput> = est
        .iter()
        .copied()
        .filter(|c| !c.paused && c.responsive && c.hello.is_some())
        .collect();
    if active_hello.is_empty() {
        active_hello = est.iter().copied().filter(|c| !c.paused && c.hello.is_some()).collect();
    }
    if active_hello.is_empty() {
        active_hello = est.iter().copied().filter(|c| c.hello.is_some()).collect();
    }

    // Order USB first so an active responsive USB panel is primary for stream dimensions.
    active_hello.sort_by_key(|c| !c.is_usb);

    let (hevc, max_w, max_h, max_fps) = if let Some(primary) = active_hello.first().and_then(|c| c.hello) {
        let all_hevc = active_hello.iter().filter_map(|c| c.hello).all(|h| h.hevc);
        let min_fps = active_hello
            .iter()
            .filter_map(|c| c.hello)
            .map(|h| h.max_fps)
            .filter(|f| *f > 0)
            .min()
            .unwrap_or(0);
        (Some(all_hevc), primary.max_w, primary.max_h, min_fps)
    } else {
        (None, 0, 0, 0)
    };

    // Quality follows active responsive clients first, falling back to any established client.
    let quality = est
        .iter()
        .filter(|c| !c.paused && c.responsive)
        .filter_map(|c| c.quality)
        .min()
        .or_else(|| est.iter().filter(|c| !c.paused).filter_map(|c| c.quality).min())
        .or_else(|| est.iter().filter_map(|c| c.quality).min());

    ArbitratedStream { ready, all_paused, hevc, max_w, max_h, max_fps, quality }
}

struct Client {
    link: &'static str,
    session: HostSession<Transport>,
    reliable: bool,
    io_stats: Arc<IoStats>,
    usb_stats: Option<Arc<rv_usb_link::LinkStats>>,
    lan_peer: Option<SharedPeer>,
    lan_established: Option<Arc<AtomicBool>>,
    established: bool,
    streaming: bool,
    connecting: bool,
    /// Skip delta frames until the first real IDR after joining, config change, RequestIdr, resume, or send error.
    need_key: bool,
    /// Bypass IDR coalescing on initial join, config change, and first gap recovery.
    idr_urgent: bool,
    last_idr_at: Instant,
    cfg_emitter: StreamConfigEmitter,
    created_at: Instant,
    last_rx_at: Instant,
    paused: bool,
    hello: Option<HelloInfo>,
    quality: Option<u8>,
    name: Option<String>,
    peer: Option<String>,
    state: State,
    message: String,
    rtt_us: Option<u32>,
    decode_us: Option<u32>,
    /// Status / shared settings must be recomputed.
    dirty: bool,
    /// LAN client left: recreate the slot (a fresh session also picks up a new PIN).
    done: bool,
    /// The link broke (USB cable / power-role swap, UDP receiver died).
    lost: bool,
    last_tick: Instant,
    last_dbg: Instant,
    last_session_err: String,
    session_err_gate: WarnGate,
    last_rx_peer_key: u64,
    locked_shown: bool,
    logs: LogAssembler,
    input_gate: WarnGate,
    input_system: bool,
    last_input_reattach: Option<Instant>,
    last_log_flush: Instant,
    /// Wi-Fi only: FEC parity floor and AIMD bitrate controller fed by `FeedbackStats`.
    fec: FecCtl,
    rate: RateCtl,
    loss_permille: u16,
    last_fb_log: Instant,
    /// Why the link was lost (GUI status / log).
    lost_reason: String,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(est) = &self.lan_established {
            est.store(false, Ordering::SeqCst);
        }
    }
}

impl Client {
    fn new(ctx: &Ctx, transport: Transport, link: &'static str) -> Result<Self, String> {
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
        let fec = FecCtl::new();
        if !reliable {
            session.set_loss_floor(fec.floor());
        }
        let now = Instant::now();
        Ok(Self {
            link,
            session,
            reliable,
            io_stats,
            usb_stats,
            lan_peer,
            lan_established,
            established: false,
            streaming: false,
            connecting: false,
            need_key: true,
            idr_urgent: true,
            last_idr_at: now,
            cfg_emitter: StreamConfigEmitter::new(),
            created_at: now,
            last_rx_at: now,
            paused: false,
            hello: None,
            quality: None,
            name: None,
            peer: None,
            state: State::Waiting,
            message: waiting_message(link).to_string(),
            rtt_us: None,
            decode_us: None,
            dirty: true,
            done: false,
            lost: false,
            last_tick: now,
            last_dbg: now,
            last_session_err: String::new(),
            session_err_gate: WarnGate::new(),
            last_rx_peer_key: rv_session::PEER_UNKNOWN,
            locked_shown: false,
            logs: LogAssembler::new(),
            input_gate: WarnGate::new(),
            input_system: crate::session_state::running_as_system(),
            last_input_reattach: None,
            last_log_flush: now,
            fec,
            rate: RateCtl::new(),
            loss_permille: 0,
            last_fb_log: now,
            lost_reason: String::new(),
        })
    }

    fn is_responsive(&self, now: Instant) -> bool {
        if !self.established || self.lost || self.done {
            return false;
        }
        let grace = if self.reliable { USB_RESPONSIVE_GRACE } else { LAN_RESPONSIVE_GRACE };
        now.saturating_duration_since(self.last_rx_at) < grace
    }

    fn is_silent_aoa(&self) -> bool {
        self.link == "usb" && !self.established && self.io_stats.dg_in.load(Ordering::Relaxed) == 0
    }

    fn arbitration_input(&self, now: Instant) -> ClientArbitrationInput {
        ClientArbitrationInput {
            is_usb: self.link != "lan",
            established: self.established && !self.lost && !self.done,
            paused: self.paused,
            responsive: self.is_responsive(now),
            hello: self.hello,
            quality: self.quality,
        }
    }

    /// Wi-Fi: follow the encoder bitrate with the send pacer.
    fn set_pace_rate(&mut self, bitrate_bps: u64) {
        if let TransportKind::Lan(h) = &self.session.io_mut().kind {
            h.pace.set_stream_bitrate(bitrate_bps);
        }
    }

    /// Cumulative counters for the benchmark.
    fn bench_tick(&self) -> crate::bench::LinkTick {
        bench_link_tick(
            self.link,
            &self.io_stats,
            self.usb_stats.as_ref(),
            self.rtt_us,
            self.decode_us,
            self.loss_permille,
            self.fec.floor(),
            if self.reliable { 100 } else { self.rate.pct() },
        )
    }

    fn lan_addr(&self) -> Option<String> {
        self.lan_peer
            .as_ref()
            .and_then(|p| p.lock().unwrap_or_else(|e| e.into_inner()).map(|a| a.to_string()))
    }

    /// Receives datagrams, ticks the session and handles its events. `is_primary`: this client
    /// decides the stream size / fps (active USB, else the only active client). `other_established`:
    /// another client is streaming, so this one must not block the loop waiting for packets.
    fn pump(&mut self, ctx: &mut Ctx, is_primary: bool, other_established: bool) {
        let blocking = !self.established && !other_established;
        let max_rx_batch = if self.established { 64 } else { 1 };
        let idle_wait = if self.connecting { Duration::from_millis(2) } else { Duration::from_millis(25) };
        for _ in 0..max_rx_batch {
            let rx_res = if blocking {
                self.session.io_mut().recv(idle_wait)
            } else {
                self.session.io_mut().try_recv()
            };
            match rx_res {
                Ok(Some(dg)) => {
                    let rx_now = Instant::now();
                    if let Some(addr) = self.lan_peer.as_ref().and_then(|p| *p.lock().unwrap_or_else(|e| e.into_inner())) {
                        self.last_rx_peer_key = rv_session::peer_key(&addr);
                    }
                    if !self.established && !self.connecting && dg.first() == Some(&rv_session::HS_MAGIC) {
                        self.connecting = true;
                        self.peer = self.lan_addr();
                        self.state = State::Connecting;
                        self.message = "Đang bắt tay bảo mật với thiết bị...".into();
                        self.dirty = true;
                    }
                    match self.session.handle_datagram_from(self.last_rx_peer_key, &dg, rx_now) {
                        Ok(()) => {
                            let was_responsive = self.is_responsive(rx_now);
                            self.last_rx_at = rx_now;
                            if self.established && !was_responsive {
                                self.dirty = true;
                            }
                        }
                        Err(e) => match e {
                            rv_session::SessionError::RateLimited => {
                                if self.session_err_gate.should_log("rate_limited") {
                                    warn!("handshake rate limited ({})", self.link);
                                }
                            }
                            rv_session::SessionError::Locked(ms) => {
                                warn!("peer locked out after wrong OTP ({ms} ms left, {})", self.link);
                                if !self.established {
                                    self.state = State::Waiting;
                                    self.message = format!("Sai mã OTP nhiều lần, thiết bị bị khóa tạm thời ({} giây)", ms / 1000 + 1);
                                    self.dirty = true;
                                }
                            }
                            e => {
                                let msg = e.to_string();
                                self.last_session_err = msg.clone();
                                if self.session_err_gate.should_log(&msg) {
                                    warn!("session ({}): {msg}", self.link);
                                }
                            }
                        },
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("link lost ({}): {e}", self.link);
                    self.lost_reason = e;
                    self.lost = true;
                    return;
                }
            }
        }
        if self.last_tick.elapsed() >= Duration::from_millis(100) {
            self.session.tick(Instant::now());
            self.last_tick = Instant::now();
        }
        if self.last_dbg.elapsed() >= Duration::from_secs(2) {
            self.last_dbg = Instant::now();
            let stage = if self.streaming {
                "streaming"
            } else if self.established {
                "established (waiting for first video frame)"
            } else if self.connecting {
                "handshake in progress (client msg1 seen, not yet established)"
            } else if self.io_stats.dg_in.load(Ordering::Relaxed) == 0 {
                "idle (no datagram received from client yet)"
            } else {
                "handshake (datagrams seen, not established)"
            };
            let raw = self
                .usb_stats
                .as_ref()
                .map(|u| {
                    let loc = u.location();
                    format!(
                        " usb_dev={}-{} usb_raw_in={}B usb_raw_out={}B write_errors={} pipe_err={:?}",
                        loc.bus,
                        loc.address,
                        u.raw_in_bytes.load(Ordering::Relaxed),
                        u.raw_out_bytes.load(Ordering::Relaxed),
                        u.write_errors.load(Ordering::Relaxed),
                        u.last_error().unwrap_or_default()
                    )
                })
                .unwrap_or_default();
            debug!(
                "link-stats link={} stage={stage} in={}dg/{}B out={}dg/{}B{raw} last_session_err={:?}",
                self.link,
                self.io_stats.dg_in.load(Ordering::Relaxed),
                self.io_stats.bytes_in.load(Ordering::Relaxed),
                self.io_stats.dg_out.load(Ordering::Relaxed),
                self.io_stats.bytes_out.load(Ordering::Relaxed),
                self.last_session_err,
            );
        }

        while let Some(ev) = self.session.poll_session_event() {
            match ev {
                HostSessionEvent::Established { client_static } => {
                    let now = Instant::now();
                    self.established = true;
                    self.connecting = false;
                    self.streaming = false;
                    self.need_key = true;
                    self.idr_urgent = true;
                    self.last_idr_at = now;
                    self.last_rx_at = now;
                    self.cfg_emitter.reset();
                    self.paused = false;
                    self.last_session_err.clear();
                    let _ = self.session_err_gate.recovered();
                    if let Some(est) = &self.lan_established {
                        est.store(true, Ordering::SeqCst);
                    }
                    let peer = self
                        .lan_addr()
                        .unwrap_or_else(|| client_static[..6].iter().map(|b| format!("{b:02x}")).collect::<String>());
                    if self.link == "lan" {
                        *ctx.sh.lan_peer_name.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(("Thiết bị Wi-Fi".to_string(), peer.clone()));
                        ctx.sh.reliable_link.store(false, Ordering::Relaxed);
                        ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
                    }
                    info!("both: client {} đã kết nối ({peer})", self.link);
                    self.peer = Some(peer);
                    self.state = State::Connected;
                    self.message = "Đã kết nối, đang chuẩn bị truyền hình ảnh".into();
                    if let Some(a) = ctx.active {
                        let act = self.cfg_emitter.emit_structural(WireStreamConfig::from_active(a), now);
                        ctx.send_wire_config(&mut self.session, act);
                        self.set_pace_rate(a.bitrate_bps as u64);
                    }
                    LAST_IDR_GRANT_MS.store(mono_ms(), Ordering::Relaxed);
                    ctx.sh.idr.store(true, Ordering::Relaxed);
                    ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
                    ctx.sh.set_ready(true);
                    let mic_link = crate::mic::source_arbiter::MicSourceLink::from_link_str(self.link);
                    ctx.mic.set_link_connected(mic_link, true);
                    self.dirty = true;
                }
                HostSessionEvent::Disconnected => {
                    info!("client {} disconnected; waiting for a new connection", self.link);
                    self.established = false;
                    self.streaming = false;
                    self.connecting = false;
                    self.need_key = true;
                    self.idr_urgent = true;
                    self.cfg_emitter.reset();
                    self.paused = false;
                    self.hello = None;
                    self.quality = None;
                    self.rtt_us = None;
                    self.decode_us = None;
                    if let Some(est) = &self.lan_established {
                        est.store(false, Ordering::SeqCst);
                    }
                    // The client may vanish with fingers down: lift every contact if no other client is active.
                    if !other_established {
                        if let Some(inj) = ctx.injector.as_mut() {
                            inj.release_all();
                        }
                    }
                    self.state = State::Waiting;
                    self.message = "Thiết bị đã ngắt kết nối, đang chờ kết nối lại...".into();
                    self.peer = None;
                    self.name = None;
                    if self.link == "lan" {
                        self.done = true; // recreate the slot (new session = current PIN)
                    } else {
                        *ctx.sh.peer_name.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    }
                    let mic_link = crate::mic::source_arbiter::MicSourceLink::from_link_str(self.link);
                    ctx.mic.set_link_connected(mic_link, false);
                    ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
                    self.dirty = true;
                }
                HostSessionEvent::Input { event, .. } => {
                    if matches!(event, rv_proto::InputEvent::SecureAttention)
                        && control::json_mode()
                        && crate::session_state::running_as_system()
                    {
                        control::emit(&serde_json::json!({"event": "sas_req"}));
                    } else if ctx.sh.locked.load(Ordering::Relaxed) {
                        if self.input_gate.should_log("locked") {
                            warn!("input: bỏ qua thao tác vì màn hình đang khóa");
                        }
                    } else if let Some(inj) = ctx.injector.as_mut() {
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
                        if res.is_err()
                            && self.input_system
                            && self.last_input_reattach.is_none_or(|t| t.elapsed() >= reattach_gap)
                        {
                            self.last_input_reattach = Some(Instant::now());
                            inj.on_desktop_changed();
                            res = inj.inject(&event);
                        }
                        match res {
                            Ok(()) => {
                                if let Some(n) = self.input_gate.recovered() {
                                    info!("input: hoạt động trở lại (đã ẩn {n} cảnh báo lặp lại)");
                                }
                            }
                            Err(e) => {
                                if self.input_gate.should_log(&e.to_string()) {
                                    warn!("input: {e}");
                                }
                            }
                        }
                    }
                }
                HostSessionEvent::Control(ControlMessage::RequestIdr) => {
                    // Initial join, post-config-change, and first gap recovery bypass coalescing
                    // immediately; repeated loss-storm requests coalesce briefly with a guaranteed deferred grant.
                    crate::health::on_idr_request();
                    self.need_key = true;
                    let now = mono_ms();
                    let last = LAST_IDR_GRANT_MS.load(Ordering::Relaxed);
                    let window = if self.reliable { IDR_COALESCE_RELIABLE_MS } else { IDR_COALESCE_MS };
                    let urgent = !self.streaming || self.idr_urgent;
                    if urgent || now.saturating_sub(last) >= window {
                        self.idr_urgent = false;
                        LAST_IDR_GRANT_MS.store(now, Ordering::Relaxed);
                        DEFERRED_IDR_AT_MS.store(0, Ordering::Relaxed);
                        crate::health::on_idr_granted();
                        ctx.sh.idr.store(true, Ordering::Relaxed);
                        ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
                    } else {
                        crate::health::on_idr_coalesced();
                        DEFERRED_IDR_AT_MS.store((last + window).max(1), Ordering::Relaxed);
                        if self.last_fb_log.elapsed() >= Duration::from_secs(5) {
                            debug!("client {}: RequestIdr coalesced ({} ms since last key frame request); granted when the window ends", self.link, now.saturating_sub(last));
                        }
                    }
                }
                HostSessionEvent::Control(ControlMessage::PauseVideo(p)) => {
                    self.paused = p;
                    if p && !other_established {
                        if let Some(inj) = ctx.injector.as_mut() {
                            inj.release_all();
                        }
                    } else if !p {
                        self.need_key = true;
                        self.idr_urgent = true;
                        ctx.sh.idr.store(true, Ordering::Relaxed);
                        ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
                    }
                    self.dirty = true;
                }
                HostSessionEvent::Control(ControlMessage::QualitySliderUpdate { quality, width, height, fps }) => {
                    let sh = &ctx.sh;
                    self.quality = Some(quality.clamp(1, 100));
                    // Size / fps follow the primary client only; quality is the minimum of active clients.
                    if is_primary {
                        if width > 0 && height > 0 {
                            sh.width.store(width as u32, Ordering::Relaxed);
                            sh.height.store(height as u32, Ordering::Relaxed);
                        }
                        if fps > 0 {
                            sh.fps.store((fps as u32).min(240), Ordering::Relaxed);
                        }
                    }
                    sh.bump();
                    self.dirty = true;
                    info!("client {} slider: quality {quality}, {width}x{height}@{fps}", self.link);
                }
                HostSessionEvent::Control(ControlMessage::Hello { codecs, max_w, max_h, max_fps, .. }) => {
                    let hevc = codecs & rv_proto::codec_mask::H265 != 0;
                    self.hello = Some(HelloInfo { hevc, max_w: max_w as u32, max_h: max_h as u32, max_fps: max_fps as u32 });
                    self.dirty = true;
                    info!("client {} Hello: codecs mask {codecs:#x} (hevc={hevc}), max {max_w}x{max_h}@{max_fps}", self.link);
                    // Rebuild the virtual display only for the first client (never kick the other
                    // one off); a Wi-Fi client alone does not resize it while a USB device is attached.
                    let adopt = !other_established
                        && (self.link != "lan"
                            || (!ctx.sh.usb_present.load(Ordering::Relaxed) && ctx.sh.usb_slot_free.load(Ordering::Relaxed)));
                    if adopt {
                        adopt_client_mode(&ctx.sh, max_w as u32, max_h as u32);
                    }
                }
                HostSessionEvent::Control(ControlMessage::DeviceInfo { name }) => {
                    info!("client {} DeviceInfo: {name:?}", self.link);
                    if self.link == "lan" {
                        let addr = self.lan_addr().unwrap_or_default();
                        *ctx.sh.lan_peer_name.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((name.clone(), addr));
                    } else {
                        *ctx.sh.peer_name.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.clone());
                    }
                    ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
                    self.name = Some(name.clone());
                    self.peer = Some(name);
                    self.dirty = true;
                }
                HostSessionEvent::Control(ControlMessage::FeedbackStats { rtt_us, decode_us, loss_permille, recv_kbps }) => {
                    self.rtt_us = Some(rtt_us);
                    self.decode_us = (decode_us > 0).then_some(decode_us);
                    if !self.reliable {
                        self.loss_permille = loss_permille;
                        self.fec.on_feedback(loss_permille);
                        self.session.set_loss_floor(self.fec.floor());
                        let before = self.rate.pct();
                        if let Some(pct) = self.rate.on_feedback(loss_permille, rtt_us, Instant::now()) {
                            info!(
                                "LAN rate control: bitrate {before}% -> {pct}% (loss {loss_permille} permille, rtt {} us, recv {recv_kbps} kbps)",
                                rtt_us
                            );
                        }
                        if loss_permille > 0 && self.last_fb_log.elapsed() >= Duration::from_secs(5) {
                            self.last_fb_log = Instant::now();
                            info!(
                                "LAN feedback: loss {loss_permille} permille, rtt {} us, recv {recv_kbps} kbps, fec floor {:.3}, rate {}%",
                                rtt_us,
                                self.fec.floor(),
                                self.rate.pct()
                            );
                        }
                    }
                }
                HostSessionEvent::Control(ControlMessage::LogChunk { name, seq, last, data }) => {
                    if let Some(done) = self.logs.push(&name, seq, last, &data, Instant::now()) {
                        save_android_log(&done);
                    }
                }
                HostSessionEvent::Control(ControlMessage::ShowWindowsKeyboard { show }) => {
                    std::thread::spawn(move || crate::textfocus::set_windows_keyboard(show));
                }
                HostSessionEvent::MicAudio(pkt) => {
                    let mic_link = crate::mic::source_arbiter::MicSourceLink::from_link_str(self.link);
                    ctx.mic.push_audio(mic_link, pkt);
                }
                HostSessionEvent::MicState(st) => {
                    let mic_link = crate::mic::source_arbiter::MicSourceLink::from_link_str(self.link);
                    ctx.mic.on_client_state(mic_link, st);
                    self.dirty = true;
                }
                HostSessionEvent::Control(_) => {}
            }
        }

        // Lock-screen transitions: tell the user (GUI status) what to do.
        let locked = ctx.sh.locked.load(Ordering::Relaxed);
        if locked != self.locked_shown && self.established {
            self.locked_shown = locked;
            self.message = if locked {
                crate::session_state::LOCKED_MESSAGE.to_string()
            } else if self.streaming {
                "Đang truyền màn hình".to_string()
            } else {
                "Đã kết nối, đang chuẩn bị truyền hình ảnh".to_string()
            };
            self.dirty = true;
        }
        if self.last_log_flush.elapsed() >= Duration::from_secs(1) {
            self.last_log_flush = Instant::now();
            for done in self.logs.flush_stale(Instant::now(), Duration::from_secs(3)) {
                save_android_log(&done);
            }
        }
    }

    /// Sends one encoded frame enforcing strict `VideoConfig -> IDR` ordering; returns true when sent.
    fn send_video(&mut self, ctx: &Ctx, v: &VideoOut) -> bool {
        let wcfg = WireStreamConfig::from_video_out(v);
        let needs_cfg = self.cfg_emitter.needs_structural(wcfg);
        if (needs_cfg || self.need_key) && !v.key {
            if needs_cfg {
                self.need_key = true;
                self.idr_urgent = true;
                ctx.sh.idr.store(true, Ordering::Relaxed);
            }
            crate::health::on_delta_discarded();
            return false;
        }
        if needs_cfg {
            let act = self.cfg_emitter.emit_structural(wcfg, Instant::now());
            ctx.send_wire_config(&mut self.session, act);
        }
        if self.reliable {
            self.session.set_loss(0.0); // ordered, lossless pipe: FEC parity is wasted bytes
        } else if v.key {
            // Protect LAN IDR keyframe bursts (>= 8% FEC headroom) without adding latency.
            self.session.set_loss_floor(self.fec.keyframe_floor());
        }
        self.session.set_codec(v.codec_flag);
        let res = self.session.send_video_frame(v.frame_id, v.ts_us, &v.data, v.key);
        if !self.reliable && v.key {
            self.session.set_loss_floor(self.fec.floor());
        }
        match res {
            Err(e) => {
                warn!("video send to {} ({} B, key={}): {e}", self.link, v.data.len(), v.key);
                crate::health::on_send_failed();
                // Part of the frame may have gone out: this client's chain is broken, so it only gets
                // frames again from the next key frame.
                self.need_key = true;
                self.idr_urgent = true;
                ctx.sh.idr.store(true, Ordering::Relaxed);
                false
            }
            Ok(_) => {
                if v.key {
                    self.need_key = false;
                    self.last_idr_at = Instant::now();
                } else if self.streaming && self.last_idr_at.elapsed() >= Duration::from_secs(1) {
                    // Clean streaming restored: re-arm immediate bypass for the next first gap recovery.
                    self.idr_urgent = true;
                }
                if !self.streaming {
                    self.streaming = true;
                    self.state = State::Streaming;
                    self.message = if ctx.sh.locked.load(Ordering::Relaxed) {
                        crate::session_state::LOCKED_MESSAGE.to_string()
                    } else {
                        "Đang truyền màn hình".to_string()
                    };
                    self.dirty = true;
                }
                true
            }
        }
    }
}

/// Derives the shared encoder inputs from every active, responsive established client.
fn sync_shared(sh: &Shared, usb: &Option<Client>, lan: &Option<Client>) {
    let now = Instant::now();
    let inputs: Vec<ClientArbitrationInput> = usb
        .iter()
        .chain(lan.iter())
        .map(|c| c.arbitration_input(now))
        .collect();
    let arb = arbitrate_clients(&inputs);
    sh.set_ready(arb.ready);
    if sh.set_paused(arb.all_paused) && !arb.all_paused {
        sh.idr.store(true, Ordering::Relaxed);
        sh.cursor_reset.store(true, Ordering::Relaxed);
    }
    let mut changed = false;
    if let Some(hevc) = arb.hevc {
        if sh.client_hevc.swap(hevc, Ordering::SeqCst) != hevc {
            changed = true;
        }
    }
    if sh.client_max_w.swap(arb.max_w, Ordering::Relaxed) != arb.max_w {
        changed = true;
    }
    if sh.client_max_h.swap(arb.max_h, Ordering::Relaxed) != arb.max_h {
        changed = true;
    }
    if sh.client_max_fps.swap(arb.max_fps, Ordering::Relaxed) != arb.max_fps {
        changed = true;
    }
    if let Some(q) = arb.quality {
        if sh.quality.swap(q as u32, Ordering::Relaxed) != q as u32 {
            changed = true;
        }
        sh.bitrate_override_bps.store(0, Ordering::Relaxed);
    }
    if changed {
        sh.bump();
    }
}

fn state_rank(s: State) -> u8 {
    match s {
        State::Streaming => 4,
        State::Connected => 3,
        State::Connecting => 2,
        _ => 1,
    }
}

/// One `status` event summarising both slots (`clients` carries the per-client detail).
fn publish(ctx: &mut Ctx, usb: &Option<Client>, lan: &Option<Client>) {
    let cs: Vec<&Client> = usb.iter().chain(lan.iter()).collect();
    ctx.clients_json = cs
        .iter()
        .map(|c| {
            serde_json::json!({
                "link": c.link,
                "state": c.state.as_str(),
                "peer": c.peer,
                "name": c.name,
            })
        })
        .collect();
    let mut best: Option<&Client> = None;
    for c in &cs {
        if best.is_none_or(|b| state_rank(c.state) > state_rank(b.state)) {
            best = Some(*c);
        }
    }
    let active: Vec<&Client> = cs.iter().copied().filter(|c| c.established).collect();
    match best {
        Some(b) if b.established || b.connecting => {
            let (state, link) = (b.state, b.link);
            let (peer, message) = if active.len() >= 2 {
                let names: Vec<String> = active.iter().map(|c| c.peer.clone().unwrap_or_else(|| c.link.to_string())).collect();
                let msg = if matches!(state, State::Streaming) {
                    "Đang truyền tới 2 thiết bị (USB + Wi-Fi)".to_string()
                } else {
                    b.message.clone()
                };
                (Some(names.join(" + ")), msg)
            } else {
                (b.peer.clone(), b.message.clone())
            };
            ctx.set_status(state, link, peer, &message);
        }
        Some(b) if b.state == State::Waiting && !b.message.is_empty() && b.message.starts_with("Sai mã") => {
            let (link, msg) = (b.link, b.message.clone());
            ctx.set_status(State::Waiting, link, None, &msg);
        }
        _ => {
            ctx.set_status(State::Waiting, "none", None, "Đang chờ thiết bị: cắm cáp USB hoặc kết nối qua Wi-Fi/LAN");
        }
    }
}

/// Probes the USB device in the background; hands every opened link to the session thread.
fn usb_opener_thread(sh: Arc<Shared>, scan_all: bool, token: String, tx: Sender<(Transport, &'static str)>) {
    // Bind persistent 127.0.0.1:ADB_PORT once at startup so `adbd` reverse connections NEVER fail
    // with Windows' 2 s loopback WSAECONNREFUSED (`đầu kia đã đóng`) during AOA probe windows.
    let _ = adb::ensure_listener();
    let mut next_try = Instant::now();
    let mut last_adb_arm: Option<Instant> = None;
    let mut gate = WarnGate::new();
    while !sh.stop.load(Ordering::Relaxed) {
        let slot_free = sh.usb_slot_free.load(Ordering::Relaxed);
        let aoa_silent = sh.usb_aoa_silent.load(Ordering::Relaxed);
        if !slot_free {
            if aoa_silent {
                // An unestablished AOA link has received 0 bytes for >= 2 s: arm `adb reverse` in
                // the background and immediately forward any incoming ADB connection so `run_both`
                // evicts the silent AOA slot cleanly.
                if last_adb_arm.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                    last_adb_arm = Some(Instant::now());
                    let _ = adb::ensure_listener();
                    if adb::device_present() {
                        let _ = adb::arm_reverse();
                    }
                }
                if let Ok(Some(l)) = adb::accept_pending() {
                    info!("usb: nhận kết nối ADB reverse trong lúc AOA im lặng -> chuyển sang ADB");
                    sh.usb_aoa_silent.store(false, Ordering::Relaxed);
                    if tx.send((Transport::stream(l), "adb")).is_err() {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            } else {
                last_adb_arm = None;
                std::thread::sleep(Duration::from_millis(250));
            }
            continue;
        }
        last_adb_arm = None;
        let kicked = sh.usb_kick.swap(false, Ordering::Relaxed);
        if kicked {
            sh.usb_aoa_driver_broken.store(false, Ordering::Relaxed);
            sh.usb_aoa_access_fails.store(0, Ordering::Relaxed);
        }
        let lost = sh.usb_lost_ms.load(Ordering::Relaxed);
        // Right after a USB loss (charging-role swap re-enumerates the device) probe every 200 ms
        // without waiting for the 2 s device poller; later fall back to "device present" + 2 s.
        let fast = lost != 0 && mono_ms().saturating_sub(lost - 1) < 15_000;
        if !kicked && (Instant::now() < next_try || !(fast || sh.usb_present.load(Ordering::Relaxed))) {
            // Even while idle, accept any queued ADB reverse connection immediately.
            if let Ok(Some(l)) = adb::accept_pending() {
                info!("usb: nhận kết nối ADB reverse đang chờ trên tcp:{}", rv_usb_link::ADB_PORT);
                sh.usb_slot_free.store(false, Ordering::Relaxed);
                if tx.send((Transport::stream(l), "adb")).is_err() {
                    return;
                }
                continue;
            }
            std::thread::sleep(Duration::from_millis(if fast { 100 } else { 250 }));
            continue;
        }
        match open_usb_opts(false, scan_all, &token, Some(&sh)) {
            Ok(t) => {
                if let Some(n) = gate.recovered() {
                    info!("usb: mở được link sau {n} lần thử");
                }
                let was = sh.usb_lost_ms.swap(0, Ordering::Relaxed);
                if was != 0 {
                    info!("usb: nối lại sau {} ms", mono_ms().saturating_sub(was - 1));
                }
                sh.usb_slot_free.store(false, Ordering::Relaxed);
                if tx.send(t).is_err() {
                    return;
                }
            }
            Err(e) => {
                if gate.should_log(&e) {
                    warn!("usb: {e}; thử lại");
                }
                next_try = Instant::now() + Duration::from_millis(if fast { 200 } else { 2000 });
            }
        }
    }
}

pub(super) fn run_both(ctx: &mut Ctx) -> Result<(), String> {
    info!("both: phục vụ USB và Wi-Fi/LAN đồng thời (tối đa 2 thiết bị, một encoder dùng chung)");
    let (utx, urx) = mpsc::channel::<(Transport, &'static str)>();
    {
        let (sh, token, scan_all) = (ctx.sh.clone(), ctx.usb_token.clone(), ctx.args.scan_all);
        std::thread::spawn(move || usb_opener_thread(sh, scan_all, token, utx));
    }
    let mut usb: Option<Client> = None;
    let mut lan: Option<Client> = None;
    let mut lan_retry = Instant::now();
    let mut pending_video: Option<VideoOut> = None;
    let mut last_activity = Instant::now();
    let mut last_stats_emit = Instant::now();
    let mut last_mic_vu_emit = Instant::now();
    let mut last_bench_tick = Instant::now();
    let mut last_stats: Option<(f64, u64, f64)> = None;
    let stats_epoch = Instant::now();
    let mut frame_stats = crate::frame_stats::FrameStats::new();
    let mut sync_needed = true;
    let mut last_key_sent = Instant::now();
    let mut last_resp_check = Instant::now();
    let mut last_resp_mask: (bool, bool) = (false, false);
    let mut latest_config_epoch: u64 = ctx.active.map_or(0, |a| a.config_epoch);
    let mut usb_io_fail_streak: u32 = 0;
    ctx.sh.lan_open.store(ctx.args.otp.is_none(), Ordering::Relaxed);
    info!(
        "both: LAN pairing mode = {} (host build {})",
        if ctx.args.otp.is_none() { "open / PIN-less (code 000000)" } else { "PIN (--otp)" },
        crate::sysinfo::GIT_SHA
    );
    ctx.set_status(State::Waiting, "none", None, "Đang chờ thiết bị: cắm cáp USB hoặc kết nối qua Wi-Fi/LAN");

    loop {
        let (stop, otp_changed) = ctx.poll_commands();
        if stop {
            ctx.sh.set_ready(false);
            return Ok(());
        }
        // The PSK is bound at session creation: a pending Wi-Fi session restarts with the new PIN.
        if otp_changed && lan.as_ref().is_some_and(|c| !c.established) {
            lan = None;
            sync_needed = true;
        }

        // ---- LAN slot (always present) ----
        if lan.is_none() && Instant::now() >= lan_retry {
            if ctx.lan.is_none() {
                let mut host_id = [0u8; 16];
                host_id.copy_from_slice(&ctx.kp.public_bytes()[..16]);
                match open_lan(ctx.args.bind, host_id, ctx.sh.clone()) {
                    Ok(h) => {
                        ctx.lan = Some(h);
                        if ctx.sh.lan_error.lock().map(|mut g| g.take().is_some()).unwrap_or(false) {
                            info!("LAN: cổng {} đã mở lại bình thường", ctx.args.bind.port());
                            ctx.emit_status();
                        }
                    }
                    Err(e) => {
                        warn!("LAN: {e}; USB vẫn hoạt động, thử lại sau 5 s");
                        let msg = format!(
                            "Wi-Fi/LAN không dùng được: không mở được cổng UDP {} ({e}). Có thể chương trình khác đang chiếm cổng \
                             (kiểm tra: netstat -ano -p UDP | findstr {}). Đang thử lại mỗi 5 giây.",
                            ctx.args.bind.port(),
                            ctx.args.bind.port()
                        );
                        let changed = ctx.sh.lan_error.lock().map(|mut g| g.replace(msg.clone()).as_deref() != Some(msg.as_str())).unwrap_or(false);
                        if changed {
                            ctx.emit_status();
                        }
                        lan_retry = Instant::now() + Duration::from_secs(5);
                    }
                }
            }
            if let Some(h) = ctx.lan.clone() {
                match Client::new(ctx, Transport::lan(h), "lan") {
                    Ok(c) => {
                        lan = Some(c);
                        sync_needed = true;
                    }
                    Err(e) => {
                        warn!("LAN session: {e}");
                        lan_retry = Instant::now() + Duration::from_secs(2);
                    }
                }
            }
        }
        // ---- USB slot (filled by the opener thread, or evicting a silent AOA slot with live ADB) ----
        while let Ok((t, link)) = urx.try_recv() {
            if let Some(cur) = usb.as_ref() {
                if link == "adb" && cur.is_silent_aoa() {
                    info!("both: thay thế slot AOA im lặng (0 B) bằng kết nối ADB reverse đang chờ");
                    usb = None;
                    ctx.sh.usb_aoa_silent.store(false, Ordering::Relaxed);
                } else {
                    continue; // active USB slot already present; drop duplicate link
                }
            }
            match Client::new(ctx, t, link) {
                Ok(c) => {
                    ctx.sh.usb_link_open.store(true, Ordering::Relaxed);
                    ctx.sh.usb_aoa_silent.store(false, Ordering::Relaxed);
                    ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
                    usb = Some(c);
                    sync_needed = true;
                }
                Err(e) => {
                    warn!("USB session: {e}");
                    ctx.sh.usb_slot_free.store(true, Ordering::Relaxed);
                }
            }
        }

        // ---- network / handshake / input for every client ----
        let now_loop = Instant::now();
        let usb_est = usb.as_ref().is_some_and(|c| c.established);
        let usb_active_primary = usb
            .as_ref()
            .is_some_and(|c| c.established && !c.paused && c.is_responsive(now_loop));
        let lan_est = lan.as_ref().is_some_and(|c| c.established);
        if let Some(c) = usb.as_mut() {
            c.pump(ctx, true, lan_est);
        }
        if let Some(c) = lan.as_mut() {
            c.pump(ctx, !usb_active_primary, usb_est);
        }

        // Signal opener thread if an unestablished AOA slot has been silent (0 B) for >= 2 s.
        let aoa_silent_now = usb
            .as_ref()
            .is_some_and(|c| c.is_silent_aoa() && c.created_at.elapsed() >= AOA_SILENT_THRESHOLD);
        ctx.sh.usb_aoa_silent.store(aoa_silent_now, Ordering::Relaxed);

        // Evict a dead/abandoned unhandshaked ADB TCP socket after 10 s of 0 bytes so the slot frees up.
        if let Some(c) = usb.as_mut() {
            if c.link == "adb"
                && !c.established
                && c.io_stats.dg_in.load(Ordering::Relaxed) == 0
                && c.created_at.elapsed() >= ADB_HANDSHAKE_STALE_TIMEOUT
            {
                warn!("both: kết nối ADB chưa bắt tay im lặng 10 s (0 B); đóng để sẵn sàng nhận kết nối mới");
                c.lost_reason = "adb handshake idle timeout".into();
                c.lost = true;
            }
        }

        if usb.as_ref().is_some_and(|c| c.established) {
            if usb_io_fail_streak != 0 {
                usb_io_fail_streak = 0;
            }
            ctx.sh.usb_aoa_driver_broken.store(false, Ordering::Relaxed);
            ctx.sh.usb_aoa_access_fails.store(0, Ordering::Relaxed);
        }

        // Periodically detect responsiveness transitions so a stale/unresponsive slot yields
        // arbitration promptly without waiting for IDLE_TIMEOUT.
        if last_resp_check.elapsed() >= Duration::from_millis(500) {
            last_resp_check = now_loop;
            let cur_mask = (
                usb.as_ref().is_some_and(|c| c.is_responsive(now_loop)),
                lan.as_ref().is_some_and(|c| c.is_responsive(now_loop)),
            );
            if cur_mask != last_resp_mask {
                last_resp_mask = cur_mask;
                sync_needed = true;
            }
        }

        // ---- broken / finished links ----
        if usb.as_ref().is_some_and(|c| c.lost) {
            let immediate_aoa_io_err = usb.as_ref().is_some_and(|c| {
                c.link == "usb"
                    && !c.established
                    && c.usb_stats.as_ref().is_some_and(|st| st.raw_in_bytes.load(Ordering::Relaxed) == 0)
                    && c.lost_reason.contains("Input/Output Error")
            });
            if immediate_aoa_io_err {
                usb_io_fail_streak = usb_io_fail_streak.saturating_add(1);
                if usb_io_fail_streak >= 3 {
                    warn!("usb: AOA mở được nhưng đọc bulk báo Input/Output Error 0 byte liên tiếp ({usb_io_fail_streak} lần) — giao diện AOA (MI_00) thiếu driver WinUSB; báo GUI cài WinUSB và tạm giãn nhịp thử lại");
                    ctx.sh.usb_lost_ms.store(0, Ordering::Relaxed);
                    ctx.sh.usb_aoa_driver_broken.store(true, Ordering::Relaxed);
                } else {
                    warn!("usb: mất kết nối (đổi vai trò sạc?) → chờ thiết bị…");
                    ctx.sh.usb_lost_ms.store(mono_ms() + 1, Ordering::Relaxed);
                }
            } else {
                usb_io_fail_streak = 0;
                warn!("usb: mất kết nối (đổi vai trò sạc?) → chờ thiết bị…");
                ctx.sh.usb_lost_ms.store(mono_ms() + 1, Ordering::Relaxed);
            }
            usb = None; // closes the link before the opener may probe again
            ctx.sh.usb_link_open.store(false, Ordering::Relaxed);
            ctx.sh.usb_aoa_silent.store(false, Ordering::Relaxed);
            *ctx.sh.peer_name.lock().unwrap_or_else(|e| e.into_inner()) = None;
            ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
            if !lan_est {
                if let Some(inj) = ctx.injector.as_mut() {
                    inj.release_all();
                }
            }
            ctx.mic.set_link_connected(crate::mic::source_arbiter::MicSourceLink::Usb, false);
            ctx.sh.usb_slot_free.store(true, Ordering::Relaxed);
            sync_needed = true;
        }
        if lan.as_ref().is_some_and(|c| c.lost || c.done) {
            if let Some(c) = lan.as_ref().filter(|c| c.lost) {
                let msg = format!("Wi-Fi/LAN: bộ nhận UDP dừng ({}), đang mở lại cổng {}", c.lost_reason, ctx.args.bind.port());
                if let Ok(mut g) = ctx.sh.lan_error.lock() {
                    *g = Some(msg);
                }
                ctx.emit_status();
                ctx.lan = None; // the UDP receiver died: bind a fresh socket
                lan_retry = Instant::now() + Duration::from_secs(1);
            }
            lan = None;
            *ctx.sh.lan_peer_name.lock().unwrap_or_else(|e| e.into_inner()) = None;
            ctx.sh.reliable_link.store(true, Ordering::Relaxed);
            ctx.mic.set_link_connected(crate::mic::source_arbiter::MicSourceLink::Lan, false);
            ctx.sh.dev_refresh.store(true, Ordering::Relaxed);
            sync_needed = true;
        }

        // ---- Wi-Fi congestion control: scale the encoder bitrate (never above the user's setting) ----
        {
            let usb_now = usb.as_ref().is_some_and(|c| c.established && c.is_responsive(now_loop));
            let want = match lan.as_ref().filter(|c| c.established && !c.reliable) {
                Some(c) if !usb_now => c.rate.pct(),
                _ => 100,
            };
            if ctx.sh.lan_rate_pct.swap(want, Ordering::Relaxed) != want {
                info!("LAN rate control: encoder bitrate scale -> {want}%");
                ctx.sh.bump();
            }
            if lan.as_ref().is_some_and(|c| c.streaming) && last_key_sent.elapsed() >= LAN_SAFETY_IDR {
                last_key_sent = Instant::now();
                ctx.sh.idr.store(true, Ordering::Relaxed);
            }
            let due = DEFERRED_IDR_AT_MS.load(Ordering::Relaxed);
            if due != 0 && mono_ms() >= due && DEFERRED_IDR_AT_MS.compare_exchange(due, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                LAST_IDR_GRANT_MS.store(mono_ms(), Ordering::Relaxed);
                crate::health::on_idr_deferred();
                ctx.sh.idr.store(true, Ordering::Relaxed);
                ctx.sh.cursor_reset.store(true, Ordering::Relaxed);
            }
        }

        // ---- shared settings + status ----
        if sync_needed || usb.iter().chain(lan.iter()).any(|c| c.dirty) {
            sync_needed = false;
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                c.dirty = false;
            }
            sync_shared(&ctx.sh, &usb, &lan);
            publish(ctx, &usb, &lan);
        }

        // ---- video-thread notifications ----
        loop {
            match ctx.evrx.try_recv() {
                Ok(VideoEvent::Active(a)) => {
                    latest_config_epoch = latest_config_epoch.max(a.config_epoch);
                    ctx.active = Some(a);
                    let wcfg = WireStreamConfig::from_active(a);
                    let now = Instant::now();
                    for c in usb.iter_mut().chain(lan.iter_mut()) {
                        if c.established && c.cfg_emitter.needs_structural(wcfg) {
                            c.need_key = true;
                            c.idr_urgent = true;
                            if !c.cfg_emitter.has_sent() {
                                let act = c.cfg_emitter.emit_structural(wcfg, now);
                                ctx.send_wire_config(&mut c.session, act);
                            }
                        }
                    }
                    if let Some(c) = lan.as_mut() {
                        c.set_pace_rate(a.bitrate_bps as u64);
                    }
                }
                Ok(VideoEvent::RateUpdate { fps, bitrate_bps }) => {
                    if let Some(a) = ctx.active.as_mut() {
                        a.fps = fps;
                        a.bitrate_bps = bitrate_bps;
                    }
                    let now = Instant::now();
                    for c in usb.iter_mut().chain(lan.iter_mut()) {
                        if c.established {
                            c.cfg_emitter.note_rate(fps, bitrate_bps / 1000, now);
                        }
                    }
                    if let Some(c) = lan.as_mut() {
                        c.set_pace_rate(bitrate_bps as u64);
                    }
                }
                Ok(VideoEvent::Bitrate(bps)) => {
                    let cur_fps = if let Some(a) = ctx.active.as_mut() {
                        a.bitrate_bps = bps;
                        Some(a.fps)
                    } else {
                        None
                    };
                    let now = Instant::now();
                    if let Some(fps) = cur_fps {
                        for c in usb.iter_mut().chain(lan.iter_mut()) {
                            if c.established {
                                c.cfg_emitter.note_rate(fps, bps / 1000, now);
                            }
                        }
                    }
                    if let Some(c) = lan.as_mut() {
                        c.set_pace_rate(bps as u64);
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
        if let Some(cf) = ctx.sh.codec_flag.load(Ordering::SeqCst).try_into().ok().filter(|c: &u8| *c != 0) {
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                c.session.set_codec(cf);
            }
        }

        if !usb.iter().chain(lan.iter()).any(|c| c.established) {
            // Nobody is listening: drop what the pipeline queued.
            pending_video = None;
            while ctx.vrx.try_recv().is_ok() {}
            while ctx.arx.try_recv().is_ok() {}
            while ctx.curx.try_recv().is_ok() {}
            if usb.is_none() && lan.is_none() {
                std::thread::sleep(Duration::from_millis(25)); // no recv timeout to pace the loop
            }
            continue;
        }
        {
            let now = Instant::now();
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                if c.established {
                    let act = c.cfg_emitter.poll_rate(now);
                    ctx.send_wire_config(&mut c.session, act);
                }
            }
        }
        if ctx.sh.log_request.swap(false, Ordering::SeqCst) {
            if let Some(c) = usb.iter_mut().chain(lan.iter_mut()).find(|c| c.established) {
                let _ = c.session.send_control(ControlMessage::RequestLog);
                info!("đã gửi yêu cầu lấy log từ thiết bị Android ({})", c.link);
            }
        }
        if ctx.mic.take_config_dirty() {
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                if c.established {
                    let mic_link = crate::mic::source_arbiter::MicSourceLink::from_link_str(c.link);
                    let cfg = ctx.mic.mic_config_for(mic_link);
                    let _ = c.session.send_mic_config(&cfg);
                }
            }
            ctx.emit_status_quiet();
        }
        if let Some((src, telem)) = ctx.mic.take_telemetry() {
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                if c.established
                    && crate::mic::source_arbiter::MicSourceLink::from_link_str(c.link) == src
                {
                    let _ = c.session.send_mic_telemetry(&telem);
                }
            }
        }
        if last_mic_vu_emit.elapsed() >= Duration::from_millis(250) {
            last_mic_vu_emit = Instant::now();
            if ctx.mic.status_snapshot().active_source != "none" {
                ctx.emit_status_quiet();
            }
        }

        // ---- benchmark: control commands towards the clients + 1 s link counters ----
        {
            let mut sent_to = 0usize;
            for (action, phase, secs) in crate::bench::take_outbox() {
                for c in usb.iter_mut().chain(lan.iter_mut()) {
                    if c.established && c.session.send_control(ControlMessage::BenchCommand { action, phase, secs }).is_ok() {
                        sent_to += 1;
                    }
                }
            }
            crate::bench::delivered(sent_to);
            if crate::bench::active() && last_bench_tick.elapsed() >= Duration::from_secs(1) {
                last_bench_tick = Instant::now();
                for c in usb.iter().chain(lan.iter()).filter(|c| c.established) {
                    crate::bench::link_tick(c.bench_tick());
                }
            }
        }

        // ---- fan-out: cursor, video, audio ----
        let mut did_work = false;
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
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                if c.established {
                    let _ = c.session.send_control(msg.clone());
                }
            }
        }
        loop {
            let next = if let Some(v) = pending_video.take() { Ok(v) } else { ctx.vrx.try_recv() };
            match next {
                Ok(v) => {
                    did_work = true;
                    let t_send = Instant::now();
                    let chan_ms = t_send.saturating_duration_since(v.enq).as_secs_f64() * 1000.0;
                    // Drop frames from superseded config epochs so stale frames never follow a new VideoConfig.
                    if v.config_epoch < latest_config_epoch {
                        crate::health::on_delta_discarded();
                        crate::bench::on_frame_sent(false, chan_ms, 0.0);
                        continue;
                    }
                    latest_config_epoch = latest_config_epoch.max(v.config_epoch);
                    let mut any = false;
                    if v.key {
                        last_key_sent = Instant::now();
                    }
                    for c in usb.iter_mut().chain(lan.iter_mut()) {
                        if c.established && !c.paused && c.send_video(&*ctx, &v) {
                            any = true;
                        }
                    }
                    crate::bench::on_frame_sent(any, chan_ms, t_send.elapsed().as_secs_f64() * 1000.0);
                    if any {
                        frame_stats.record(stats_epoch.elapsed().as_secs_f64());
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err("video thread stopped".into()),
            }
        }
        while let Ok(au) = ctx.arx.try_recv() {
            did_work = true;
            for c in usb.iter_mut().chain(lan.iter_mut()) {
                if c.established && !c.paused {
                    let _ = c.session.send_audio(au.seq, au.ts_us, FRAME_MS, CHANNELS_RATE, au.payload.clone());
                }
            }
        }

        if last_stats_emit.elapsed() >= Duration::from_secs(1) {
            last_stats_emit = Instant::now();
            let lead = usb.iter().chain(lan.iter()).find(|c| c.streaming).map(|c| (c.rtt_us, c.decode_us));
            if let (Some((rtt_us, decode_us)), Some((fps, kbps, encode_ms)), Some(a)) = (lead, last_stats, ctx.active) {
                if control::json_mode() {
                    control::emit(&control::stats_json(&Stats {
                        fps,
                        bitrate_kbps: kbps,
                        encode_ms,
                        rtt_ms: rtt_us.map(|r| r as f64 / 1000.0),
                        decode_ms: decode_us.map(|u| u as f64 / 1000.0),
                        encoder: a.kind.name().to_string(),
                        width: a.width,
                        height: a.height,
                        frame: frame_stats.summary(stats_epoch.elapsed().as_secs_f64()),
                    }));
                }
            }
        }

        // Wait for the next encoded frame (wakes immediately on send), 1 ms while active, 4 ms idle.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(hevc: bool, w: u32, h: u32, fps: u32) -> Option<HelloInfo> {
        Some(HelloInfo { hevc, max_w: w, max_h: h, max_fps: fps })
    }

    #[test]
    fn arbitrate_ignores_unestablished_and_silent_aoa_slot() {
        let silent_aoa = ClientArbitrationInput {
            is_usb: true,
            established: false,
            paused: false,
            responsive: false,
            hello: None,
            quality: None,
        };
        let active_lan = ClientArbitrationInput {
            is_usb: false,
            established: true,
            paused: false,
            responsive: true,
            hello: hello(true, 2800, 1752, 120),
            quality: Some(85),
        };
        let arb = arbitrate_clients(&[silent_aoa, active_lan]);
        assert!(arb.ready);
        assert!(!arb.all_paused);
        assert_eq!(arb.hevc, Some(true));
        assert_eq!((arb.max_w, arb.max_h, arb.max_fps), (2800, 1752, 120));
        assert_eq!(arb.quality, Some(85));
    }

    #[test]
    fn arbitrate_ignores_unresponsive_60hz_slot_when_120hz_client_is_active() {
        let stale_usb = ClientArbitrationInput {
            is_usb: true,
            established: true,
            paused: false,
            responsive: false,
            hello: hello(false, 1920, 1080, 60),
            quality: Some(40),
        };
        let active_lan = ClientArbitrationInput {
            is_usb: false,
            established: true,
            paused: false,
            responsive: true,
            hello: hello(true, 2800, 1752, 120),
            quality: Some(90),
        };
        let arb = arbitrate_clients(&[stale_usb, active_lan]);
        assert!(arb.ready);
        assert_eq!(arb.hevc, Some(true));
        assert_eq!((arb.max_w, arb.max_h, arb.max_fps), (2800, 1752, 120));
        assert_eq!(arb.quality, Some(90));
    }

    #[test]
    fn arbitrate_ignores_paused_slot_when_other_client_is_active() {
        let paused_lan = ClientArbitrationInput {
            is_usb: false,
            established: true,
            paused: true,
            responsive: true,
            hello: hello(false, 1280, 720, 60),
            quality: Some(30),
        };
        let active_usb = ClientArbitrationInput {
            is_usb: true,
            established: true,
            paused: false,
            responsive: true,
            hello: hello(true, 2800, 1752, 120),
            quality: Some(80),
        };
        let arb = arbitrate_clients(&[paused_lan, active_usb]);
        assert!(arb.ready);
        assert!(!arb.all_paused);
        assert_eq!(arb.hevc, Some(true));
        assert_eq!((arb.max_w, arb.max_h, arb.max_fps), (2800, 1752, 120));
        assert_eq!(arb.quality, Some(80));
    }

    #[test]
    fn arbitrate_merges_two_active_clients_with_usb_primary_and_slowest_fps() {
        let active_lan = ClientArbitrationInput {
            is_usb: false,
            established: true,
            paused: false,
            responsive: true,
            hello: hello(true, 1920, 1080, 90),
            quality: Some(60),
        };
        let active_usb = ClientArbitrationInput {
            is_usb: true,
            established: true,
            paused: false,
            responsive: true,
            hello: hello(true, 2800, 1752, 120),
            quality: Some(85),
        };
        // Even if LAN is passed first, USB wins primary panel size; FPS & quality take minimum.
        let arb = arbitrate_clients(&[active_lan, active_usb]);
        assert_eq!(arb.hevc, Some(true));
        assert_eq!((arb.max_w, arb.max_h, arb.max_fps), (2800, 1752, 90));
        assert_eq!(arb.quality, Some(60));
    }

    #[test]
    fn arbitrate_handles_zero_clients_and_all_paused() {
        let empty = arbitrate_clients(&[]);
        assert!(!empty.ready);
        assert!(!empty.all_paused);
        assert_eq!(empty.max_fps, 0);

        let paused_only = ClientArbitrationInput {
            is_usb: true,
            established: true,
            paused: true,
            responsive: true,
            hello: hello(true, 2800, 1752, 120),
            quality: Some(80),
        };
        let arb = arbitrate_clients(&[paused_only]);
        assert!(arb.ready);
        assert!(arb.all_paused);
        assert_eq!(arb.max_fps, 120);
    }
}
