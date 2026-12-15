//! Wi-Fi/LAN send pacing and congestion control (pure logic + the sender thread).
//!
//! * [`PacedSender`]: every datagram of the LAN client goes through one queue drained by a thread
//!   that uses `rv_transport::pacer::Pacer` (control/audio first, video token-bucket paced) so an IDR
//!   of 300-600 packets is spread over a few ms instead of hitting the AP/NIC as a single burst.
//! * [`RateCtl`]: simple AIMD on the client's `FeedbackStats` (loss, RTT) that scales the encoder
//!   bitrate between 30 % and 100 % of the user's quality setting.
//! * [`FecCtl`]: parity floor for Wi-Fi (2 % assumed loss from the first frame, dropped after 10 s of
//!   clean feedback, restored on any loss).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rv_session::udp::UdpIo;
use rv_session::DatagramIo;
use rv_transport::pacer::{Pacer, Priority};

/// Max queued video packets (~5 MB); the oldest are dropped beyond that (a stale frame is useless).
const MAX_QUEUED_VIDEO: usize = 4096;

/// Classifies a sealed datagram: outer header byte 5 = packet type (0x01 video); handshake
/// datagrams (0xA5 ...), audio, control and input are never delayed.
pub(super) fn classify(buf: &[u8]) -> Priority {
    if buf.first() != Some(&rv_session::HS_MAGIC) && buf.len() > 5 && buf[5] == 0x01 {
        Priority::Video
    } else {
        Priority::Control
    }
}

/// Pacing rate in bits/s for a stream of `bitrate_bps`: generous (4x, 160..600 Mbps) so a key frame
/// is spread over ~tens of ms at most, yet far smoother than a single burst.
pub(super) fn pacing_rate_bps(bitrate_bps: u64) -> u64 {
    bitrate_bps.saturating_mul(4).clamp(160_000_000, 600_000_000)
}

#[derive(Clone)]
pub(super) struct PacedSender {
    tx: Sender<(Priority, Vec<u8>)>,
    rate_bps: Arc<AtomicU64>,
}

impl PacedSender {
    /// Spawns the sender thread; it exits when every clone of the sender is dropped.
    pub(super) fn spawn(io: Arc<Mutex<UdpIo>>) -> Self {
        let (tx, rx) = mpsc::channel::<(Priority, Vec<u8>)>();
        let rate_bps = Arc::new(AtomicU64::new(pacing_rate_bps(50_000_000)));
        let rate = rate_bps.clone();
        let _ = std::thread::Builder::new().name("rv-lan-pacer".into()).spawn(move || {
            let mut pacer = Pacer::new(rate.load(Ordering::Relaxed), MAX_QUEUED_VIDEO, Instant::now());
            let mut last_rate = rate.load(Ordering::Relaxed);
            loop {
                let now = Instant::now();
                let got = if pacer.is_empty() {
                    rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                } else {
                    // Sub-ms waits are rounded up by the OS timer (1 ms resolution while the engine runs).
                    rx.recv_timeout(pacer.wait_time(now).unwrap_or(Duration::ZERO))
                };
                match got {
                    Ok((p, d)) => {
                        pacer.push(p, d);
                        while let Ok((p, d)) = rx.try_recv() {
                            pacer.push(p, d);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                let r = rate.load(Ordering::Relaxed);
                if r != last_rate {
                    pacer.set_rate_bps(r);
                    last_rate = r;
                }
                let now = Instant::now();
                let mut guard = io.lock().unwrap_or_else(|e| e.into_inner());
                while let Some(p) = pacer.pop_ready(now) {
                    guard.send(&p.data);
                }
            }
        });
        Self { tx, rate_bps }
    }

    pub(super) fn send(&self, buf: &[u8]) {
        let _ = self.tx.send((classify(buf), buf.to_vec()));
    }

    /// Follows the encoder bitrate (called on `VideoEvent::Active/Bitrate`).
    pub(super) fn set_stream_bitrate(&self, bitrate_bps: u64) {
        self.rate_bps.store(pacing_rate_bps(bitrate_bps), Ordering::Relaxed);
    }
}

/// AIMD bitrate controller (percent of the user's target, 30..=100, steps of 5).
pub(super) struct RateCtl {
    pct: u32,
    clean: u32,
    last_decrease: Option<Instant>,
    last_increase: Option<Instant>,
    min_rtt_us: u32,
}

const MIN_PCT: u32 = 30;
const LOSS_CONGESTED_PERMILLE: u16 = 15; // 1.5 % of frames
const DECREASE_GAP: Duration = Duration::from_millis(1500);
const INCREASE_GAP: Duration = Duration::from_secs(4);
const CLEAN_FEEDBACKS_FOR_INCREASE: u32 = 4;

impl RateCtl {
    pub(super) fn new() -> Self {
        Self { pct: 100, clean: 0, last_decrease: None, last_increase: None, min_rtt_us: u32::MAX }
    }

    pub(super) fn pct(&self) -> u32 {
        self.pct
    }

    /// Feeds one `FeedbackStats`; returns the new percentage when it changed.
    pub(super) fn on_feedback(&mut self, loss_permille: u16, rtt_us: u32, now: Instant) -> Option<u32> {
        if rtt_us > 0 {
            self.min_rtt_us = self.min_rtt_us.min(rtt_us);
        }
        let rtt_bad = rtt_us > 0
            && self.min_rtt_us != u32::MAX
            && rtt_us > (self.min_rtt_us.saturating_mul(3)).max(self.min_rtt_us.saturating_add(40_000));
        let congested = loss_permille >= LOSS_CONGESTED_PERMILLE || rtt_bad;
        let before = self.pct;
        if congested {
            self.clean = 0;
            if self.last_decrease.is_none_or(|t| now.saturating_duration_since(t) >= DECREASE_GAP) {
                self.pct = ((self.pct * 8 / 10) / 5 * 5).max(MIN_PCT);
                self.last_decrease = Some(now);
            }
        } else if loss_permille == 0 {
            self.clean += 1;
            if self.pct < 100
                && self.clean >= CLEAN_FEEDBACKS_FOR_INCREASE
                && self.last_decrease.is_none_or(|t| now.saturating_duration_since(t) >= INCREASE_GAP)
                && self.last_increase.is_none_or(|t| now.saturating_duration_since(t) >= INCREASE_GAP)
            {
                self.pct = (self.pct + 5).min(100);
                self.last_increase = Some(now);
            }
        } else {
            self.clean = 0; // mild loss: hold
        }
        (self.pct != before).then_some(self.pct)
    }
}

/// FEC parity floor (assumed loss 0..1) for the Wi-Fi client.
pub(super) struct FecCtl {
    clean: u32,
}

const FEC_FLOOR_LOSS: f32 = 0.02;
/// Extra FEC parity headroom for Wi-Fi/LAN IDR keyframe bursts (a single lost shard of a
/// 2800x1752 IDR forces a full RTT+re-IDR stall; PacedSender spreads the burst smoothly).
pub(super) const LAN_KEYFRAME_FEC_FLOOR: f32 = 0.08;
const FEC_CLEAN_FEEDBACKS_TO_DROP: u32 = 10;

impl FecCtl {
    pub(super) fn new() -> Self {
        Self { clean: 0 }
    }

    /// Floor to apply right now for delta frames (before any feedback: the full floor).
    pub(super) fn floor(&self) -> f32 {
        if self.clean >= FEC_CLEAN_FEEDBACKS_TO_DROP {
            0.0
        } else {
            FEC_FLOOR_LOSS
        }
    }

    /// Floor to apply for keyframe bursts on Wi-Fi/LAN (always >= 8%, even after clean delta windows).
    pub(super) fn keyframe_floor(&self) -> f32 {
        self.floor().max(LAN_KEYFRAME_FEC_FLOOR)
    }

    pub(super) fn on_feedback(&mut self, loss_permille: u16) {
        if loss_permille == 0 {
            self.clean = self.clean.saturating_add(1);
        } else {
            self.clean = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_video_vs_control() {
        let mut v = vec![0x20, 0, 0, 0, 1, 0x01, 0, 0, 0, 0, 0, 0, 9];
        assert_eq!(classify(&v), Priority::Video);
        v[5] = 0x04;
        assert_eq!(classify(&v), Priority::Control);
        assert_eq!(classify(&[0xA5, 2, 0, 0, 0, 1, 0x01]), Priority::Control);
        assert_eq!(classify(&[1, 2]), Priority::Control);
    }

    #[test]
    fn aimd_decreases_on_loss_and_recovers() {
        let t0 = Instant::now();
        let mut c = RateCtl::new();
        assert_eq!(c.on_feedback(0, 3000, t0), None);
        assert_eq!(c.on_feedback(40, 3000, t0 + Duration::from_secs(1)), Some(80));
        // rate limited: another congested report right away does not cut again
        assert_eq!(c.on_feedback(40, 3000, t0 + Duration::from_millis(1500)), None);
        assert_eq!(c.on_feedback(40, 3000, t0 + Duration::from_millis(3000)), Some(60));
        // clean feedback recovers slowly (>= 4 clean reports and 4 s since the last change)
        let mut t = t0 + Duration::from_secs(4);
        let mut last = 60;
        for _ in 0..40 {
            t += Duration::from_secs(1);
            if let Some(p) = c.on_feedback(0, 3000, t) {
                assert!(p > last && p <= 100);
                last = p;
            }
        }
        assert_eq!(c.pct(), 100);
    }

    #[test]
    fn aimd_never_below_floor_and_rtt_spike_counts() {
        let t0 = Instant::now();
        let mut c = RateCtl::new();
        c.on_feedback(0, 2000, t0);
        let mut t = t0;
        for _ in 0..30 {
            t += Duration::from_secs(2);
            c.on_feedback(0, 200_000, t); // RTT 100x the minimum
        }
        assert_eq!(c.pct(), MIN_PCT);
    }

    #[test]
    fn fec_floor_drops_after_clean_period_and_returns_on_loss() {
        let mut f = FecCtl::new();
        assert_eq!(f.floor(), FEC_FLOOR_LOSS);
        assert_eq!(f.keyframe_floor(), LAN_KEYFRAME_FEC_FLOOR);
        for _ in 0..FEC_CLEAN_FEEDBACKS_TO_DROP {
            f.on_feedback(0);
        }
        assert_eq!(f.floor(), 0.0);
        // Keyframe bursts remain protected even after clean delta windows.
        assert_eq!(f.keyframe_floor(), LAN_KEYFRAME_FEC_FLOOR);
        f.on_feedback(10);
        assert_eq!(f.floor(), FEC_FLOOR_LOSS);
        assert_eq!(f.keyframe_floor(), LAN_KEYFRAME_FEC_FLOOR);
    }

    #[test]
    fn pacing_rate_is_clamped() {
        assert_eq!(pacing_rate_bps(10_000_000), 160_000_000);
        assert_eq!(pacing_rate_bps(100_000_000), 400_000_000);
        assert_eq!(pacing_rate_bps(900_000_000), 600_000_000);
    }
}
