//! Video-stream health counters and resilience settings (bug `2026-12-06-frozen-block-ref-corruption`).
//!
//! A rectangular region that stops updating while the rest of the picture moves is reference-frame
//! corruption: an encoded frame (or part of it) never reached the decoder, later P frames reference
//! the broken area and nothing refreshes it. Every place that can lose or discard an encoded frame
//! bumps a counter here, and the encoder's self-healing mechanism (gradual intra refresh, or a
//! periodic IDR when the driver has none) is recorded so the benchmark / logs can show which one is
//! active. All process-wide, lock-free, always on (a handful of `fetch_add`s per second).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

static IDR_REQ_RECV: AtomicU64 = AtomicU64::new(0);
static IDR_GRANTED: AtomicU64 = AtomicU64::new(0);
static IDR_COALESCED: AtomicU64 = AtomicU64::new(0);
static IDR_DEFERRED: AtomicU64 = AtomicU64::new(0);
static ENC_DROPPED: AtomicU64 = AtomicU64::new(0);
static DELTAS_DISCARDED: AtomicU64 = AtomicU64::new(0);
static SEND_FAILED: AtomicU64 = AtomicU64::new(0);
static PERIODIC_IDR: AtomicU64 = AtomicU64::new(0);
static KEY_MISMATCH: AtomicU64 = AtomicU64::new(0);
static ENC_SKIPPED: AtomicU64 = AtomicU64::new(0);
/// 0 = unknown, 1 = none, 2 = intra refresh, 3 = periodic IDR.
static MECHANISM: AtomicU32 = AtomicU32::new(0);
static REFRESH_CYCLE_FRAMES: AtomicU32 = AtomicU32::new(0);
static PERIODIC_SECS: AtomicU32 = AtomicU32::new(0);

/// Cumulative counters (the benchmark report takes deltas per phase).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// `RequestIdr` control messages received from clients.
    pub idr_req_recv: u64,
    /// ... of which turned into a key frame request right away.
    pub idr_granted: u64,
    /// ... swallowed by the coalescing window (a deferred grant is queued, never lost).
    pub idr_coalesced: u64,
    /// Deferred grants issued once the coalescing window ended.
    pub idr_deferred: u64,
    /// Encoded frames dropped because the video -> session channel was full.
    pub enc_dropped: u64,
    /// Delta frames discarded on purpose while waiting for the key frame that heals a drop.
    pub deltas_discarded: u64,
    /// `send_video_frame` errors (the client is put back to "wait for key frame").
    pub send_failed: u64,
    /// Key frames forced by the periodic-IDR fallback (encoders without intra refresh).
    pub periodic_idr: u64,
    /// Encoder output whose real NAL type disagreed with what was requested.
    pub key_mismatch: u64,
    /// Source frames the encoder refused (input queue full / stalled) and the engine retried.
    pub enc_skipped: u64,
}

pub fn counters() -> Counters {
    Counters {
        idr_req_recv: IDR_REQ_RECV.load(Ordering::Relaxed),
        idr_granted: IDR_GRANTED.load(Ordering::Relaxed),
        idr_coalesced: IDR_COALESCED.load(Ordering::Relaxed),
        idr_deferred: IDR_DEFERRED.load(Ordering::Relaxed),
        enc_dropped: ENC_DROPPED.load(Ordering::Relaxed),
        deltas_discarded: DELTAS_DISCARDED.load(Ordering::Relaxed),
        send_failed: SEND_FAILED.load(Ordering::Relaxed),
        periodic_idr: PERIODIC_IDR.load(Ordering::Relaxed),
        key_mismatch: KEY_MISMATCH.load(Ordering::Relaxed),
        enc_skipped: ENC_SKIPPED.load(Ordering::Relaxed),
    }
}

pub fn on_idr_request() {
    IDR_REQ_RECV.fetch_add(1, Ordering::Relaxed);
}
pub fn on_idr_granted() {
    IDR_GRANTED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_idr_coalesced() {
    IDR_COALESCED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_idr_deferred() {
    IDR_DEFERRED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_enc_dropped() {
    ENC_DROPPED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_delta_discarded() {
    DELTAS_DISCARDED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_send_failed() {
    SEND_FAILED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_periodic_idr() {
    PERIODIC_IDR.fetch_add(1, Ordering::Relaxed);
}
pub fn on_encoder_skipped() {
    ENC_SKIPPED.fetch_add(1, Ordering::Relaxed);
}
pub fn on_key_mismatch() {
    KEY_MISMATCH.fetch_add(1, Ordering::Relaxed);
}

// ------------------------------------------------------------------ settings

/// Default full intra-refresh cycle (frames): every region is re-coded as intra once per cycle, so a
/// stale block heals within ~1 s at 120 fps even if nothing signals the loss.
pub const DEFAULT_REFRESH_CYCLE_FRAMES: u32 = 120;
/// Default period of the fallback IDR (seconds) for encoders without intra refresh.
pub const DEFAULT_PERIODIC_IDR_SECS: u32 = 5;
/// The fallback IDR is only forced at or above this bitrate: below it an IDR is a visible burst.
pub const PERIODIC_IDR_MIN_BPS: u32 = 20_000_000;

/// Pure parse of `RV_INTRA_REFRESH_FRAMES`: unset / unparsable = default, `0|off|false|no` = disabled,
/// otherwise 8..=1200 frames.
pub fn parse_refresh_cycle(v: Option<&str>) -> u32 {
    let Some(t) = v.map(|s| s.trim().to_ascii_lowercase()) else { return DEFAULT_REFRESH_CYCLE_FRAMES };
    if matches!(t.as_str(), "0" | "off" | "false" | "no") {
        return 0;
    }
    match t.parse::<u32>() {
        Ok(n) => n.clamp(8, 1200),
        Err(_) => DEFAULT_REFRESH_CYCLE_FRAMES,
    }
}

/// Intra-refresh cycle in frames (`0` = off): benchmark A/B override, else `RV_INTRA_REFRESH_FRAMES`.
pub fn refresh_cycle_frames() -> u32 {
    if let Some(v) = crate::bench::intra_refresh_override() {
        return v;
    }
    parse_refresh_cycle(std::env::var("RV_INTRA_REFRESH_FRAMES").ok().as_deref())
}

/// Pure parse of `RV_PERIODIC_IDR_SECS`: unset = default, `0|off|false|no` = disabled, else 1..=60 s.
pub fn parse_periodic_idr_secs(v: Option<&str>) -> u32 {
    let Some(t) = v.map(|s| s.trim().to_ascii_lowercase()) else { return DEFAULT_PERIODIC_IDR_SECS };
    if matches!(t.as_str(), "0" | "off" | "false" | "no") {
        return 0;
    }
    t.parse::<u32>().map_or(DEFAULT_PERIODIC_IDR_SECS, |n| n.clamp(1, 60))
}

/// Period of the fallback IDR (`None` = off): used only when the encoder has no intra refresh.
pub fn periodic_idr_period(bitrate_bps: u32) -> Option<Duration> {
    if crate::bench::intra_refresh_override() == Some(0) {
        return None; // benchmark "intra refresh off" phase: measure it without the fallback too
    }
    let secs = parse_periodic_idr_secs(std::env::var("RV_PERIODIC_IDR_SECS").ok().as_deref());
    (secs > 0 && bitrate_bps >= PERIODIC_IDR_MIN_BPS).then(|| Duration::from_secs(u64::from(secs)))
}

/// Which self-healing mechanism the active encoder uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    /// No periodic refresh (disabled by the user, or the bitrate is too low for periodic IDRs).
    None,
    /// Gradual intra refresh inside the encoder: full cycle in this many frames.
    IntraRefresh { cycle_frames: u32 },
    /// Forced IDR every N seconds.
    PeriodicIdr { secs: u32 },
}

impl Mechanism {
    pub fn describe(self) -> String {
        match self {
            Mechanism::None => "none (RequestIdr / frame-id gap detection only)".into(),
            Mechanism::IntraRefresh { cycle_frames } => format!("intra-refresh (full cycle {cycle_frames} frames)"),
            Mechanism::PeriodicIdr { secs } => format!("periodic IDR every {secs} s (no intra-refresh support)"),
        }
    }
}

/// Records the mechanism in effect (logs + benchmark notes read it back).
pub fn set_mechanism(m: Mechanism) {
    let (code, cycle, secs) = match m {
        Mechanism::None => (1, 0, 0),
        Mechanism::IntraRefresh { cycle_frames } => (2, cycle_frames, 0),
        Mechanism::PeriodicIdr { secs } => (3, 0, secs),
    };
    MECHANISM.store(code, Ordering::Relaxed);
    REFRESH_CYCLE_FRAMES.store(cycle, Ordering::Relaxed);
    PERIODIC_SECS.store(secs, Ordering::Relaxed);
    crate::bench::note("resilience.mechanism", m.describe());
}

pub fn mechanism() -> Option<Mechanism> {
    match MECHANISM.load(Ordering::Relaxed) {
        1 => Some(Mechanism::None),
        2 => Some(Mechanism::IntraRefresh { cycle_frames: REFRESH_CYCLE_FRAMES.load(Ordering::Relaxed) }),
        3 => Some(Mechanism::PeriodicIdr { secs: PERIODIC_SECS.load(Ordering::Relaxed) }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_cycle_parsing() {
        assert_eq!(parse_refresh_cycle(None), DEFAULT_REFRESH_CYCLE_FRAMES);
        assert_eq!(parse_refresh_cycle(Some("0")), 0);
        assert_eq!(parse_refresh_cycle(Some(" OFF ")), 0);
        assert_eq!(parse_refresh_cycle(Some("60")), 60);
        assert_eq!(parse_refresh_cycle(Some("2")), 8);
        assert_eq!(parse_refresh_cycle(Some("99999")), 1200);
        assert_eq!(parse_refresh_cycle(Some("abc")), DEFAULT_REFRESH_CYCLE_FRAMES);
    }

    #[test]
    fn periodic_idr_parsing() {
        assert_eq!(parse_periodic_idr_secs(None), DEFAULT_PERIODIC_IDR_SECS);
        assert_eq!(parse_periodic_idr_secs(Some("off")), 0);
        assert_eq!(parse_periodic_idr_secs(Some("0")), 0);
        assert_eq!(parse_periodic_idr_secs(Some("3")), 3);
        assert_eq!(parse_periodic_idr_secs(Some("500")), 60);
    }

    #[test]
    fn counters_accumulate() {
        let a = counters();
        on_enc_dropped();
        on_idr_request();
        on_idr_coalesced();
        let b = counters();
        assert!(b.enc_dropped > a.enc_dropped);
        assert!(b.idr_req_recv > a.idr_req_recv);
        assert!(b.idr_coalesced > a.idr_coalesced);
    }

    #[test]
    fn mechanism_roundtrip() {
        set_mechanism(Mechanism::IntraRefresh { cycle_frames: 120 });
        assert_eq!(mechanism(), Some(Mechanism::IntraRefresh { cycle_frames: 120 }));
        set_mechanism(Mechanism::PeriodicIdr { secs: 5 });
        assert_eq!(mechanism(), Some(Mechanism::PeriodicIdr { secs: 5 }));
        assert!(Mechanism::None.describe().contains("none"));
    }
}
