//! Uplink microphone receiver: 32-slot Adaptive Jitter Buffer, Opus mono 48 kHz decoder
//! with In-band FEC -> PLC -> DTX silence priority, VU level meter, and periodic `MicTelemetry`.

use std::time::{Duration, Instant};

use rv_proto::{AudioPacket, MicTelemetry};

use crate::mic::{MIC_FRAME_SAMPLES, MIC_SAMPLE_RATE};
use crate::{HostError, Result};

/// Fixed ring-buffer capacity for the adaptive jitter buffer (32 × 10 ms = 320 ms).
pub const JITTER_SLOTS: usize = 32;
/// Target jitter buffer depth on USB (5–10 ms => 1 frame of 10 ms).
pub const TARGET_FRAMES_USB: usize = 1;
/// Target jitter buffer depth on Wi-Fi/LAN (12–15 ms => 2 frames of 10 ms).
pub const TARGET_FRAMES_WIFI: usize = 2;
/// Maximum adaptive target depth on bursty Wi-Fi (6 frames = 60 ms).
pub const MAX_ADAPTIVE_TARGET_FRAMES: usize = 6;
/// Maximum consecutive PLC frames before fading cleanly to silence.
const MAX_CONSECUTIVE_PLC: u32 = 5;
/// Telemetry reporting window (1.5 s, within the 1–2 s specification).
const TELEMETRY_INTERVAL: Duration = Duration::from_millis(1500);

/// Transport profile affecting adaptive jitter buffer target depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicLinkKind {
    Usb,
    Wifi,
}

/// How the most recent 10 ms frame was produced (useful for diagnostics and unit tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeOutcome {
    /// Decoded directly from packet `N`.
    Normal,
    /// Reconstructed packet `N` using In-band FEC from packet `N + 1`.
    InBandFec,
    /// Reconstructed packet `N` using Opus Packet Loss Concealment (PLC).
    Plc,
    /// Output `0.0` silence for DTX (or after PLC timeout / empty buffer).
    DtxSilence,
}

#[derive(Debug, Clone)]
struct JitterSlot {
    seq: u16,
    packet: AudioPacket,
}

/// Signed modular difference `a - b` on 16-bit sequence numbers (`-32768..=32767`).
#[inline]
pub fn seq_diff(a: u16, b: u16) -> i32 {
    a.wrapping_sub(b) as i16 as i32
}

/// Adaptive 32-slot Jitter Buffer + Opus 48 kHz mono decoder + telemetry calculator.
pub struct MicReceiver {
    decoder: opus::Decoder,
    slots: Vec<Option<JitterSlot>>,
    link_kind: MicLinkKind,
    next_seq: Option<u16>,
    primed: bool,
    target_frames: usize,
    consecutive_plc: u32,
    dtx_expanded: bool,
    vu_level: f32,
    // RFC 3550-style inter-arrival jitter estimator (in ms).
    last_arrival: Option<Instant>,
    last_ts_us: Option<u32>,
    jitter_ms_est: f64,
    // Periodic telemetry window counters.
    window_start: Instant,
    window_expected: u32,
    window_lost: u32,
}

impl MicReceiver {
    pub fn new(link_kind: MicLinkKind) -> Result<Self> {
        let decoder = opus::Decoder::new(MIC_SAMPLE_RATE, opus::Channels::Mono)
            .map_err(|e| HostError::Other(format!("opus mic decoder: {e}")))?;
        let target_frames = match link_kind {
            MicLinkKind::Usb => TARGET_FRAMES_USB,
            MicLinkKind::Wifi => TARGET_FRAMES_WIFI,
        };
        Ok(Self {
            decoder,
            slots: vec![None; JITTER_SLOTS],
            link_kind,
            next_seq: None,
            primed: false,
            target_frames,
            consecutive_plc: 0,
            dtx_expanded: false,
            vu_level: 0.0,
            last_arrival: None,
            last_ts_us: None,
            jitter_ms_est: 0.0,
            window_start: Instant::now(),
            window_expected: 0,
            window_lost: 0,
        })
    }

    /// Updates transport kind (USB vs Wi-Fi) and adjusts target jitter depth.
    pub fn set_link_kind(&mut self, kind: MicLinkKind) {
        if self.link_kind != kind {
            self.link_kind = kind;
            self.target_frames = match kind {
                MicLinkKind::Usb => TARGET_FRAMES_USB,
                MicLinkKind::Wifi => TARGET_FRAMES_WIFI,
            };
        }
    }

    /// Clears buffered packets and resets sequence tracking (e.g. on source failover/disconnect).
    pub fn reset(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.next_seq = None;
        self.primed = false;
        self.consecutive_plc = 0;
        self.dtx_expanded = false;
        self.vu_level = 0.0;
        self.last_arrival = None;
        self.last_ts_us = None;
        self.jitter_ms_est = 0.0;
        self.window_start = Instant::now();
        self.window_expected = 0;
        self.window_lost = 0;
    }

    /// Number of packets currently stored in the 32-slot ring.
    pub fn buffered_frames(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Current adaptive target fill level (in 10 ms frames).
    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    /// Current smoothed VU meter level (`0.0..=1.0`).
    pub fn vu_level(&self) -> f32 {
        self.vu_level
    }

    /// Current estimated inter-arrival jitter in milliseconds.
    pub fn jitter_ms(&self) -> u16 {
        self.jitter_ms_est.round().clamp(0.0, u16::MAX as f64) as u16
    }

    /// Inserts an incoming uplink `AudioPacket` into the 32-slot jitter ring.
    pub fn push_packet(&mut self, pkt: AudioPacket, now: Instant) {
        // Update inter-arrival jitter estimate.
        if let (Some(prev_t), Some(prev_ts)) = (self.last_arrival, self.last_ts_us) {
            let arrival_delta_ms = now.saturating_duration_since(prev_t).as_secs_f64() * 1000.0;
            let rtp_delta_ms = pkt.capture_ts_us.wrapping_sub(prev_ts) as f64 / 1000.0;
            if rtp_delta_ms >= 0.0 && rtp_delta_ms < 500.0 {
                let d = (arrival_delta_ms - rtp_delta_ms).abs();
                self.jitter_ms_est += (d - self.jitter_ms_est) / 16.0;
                self.adapt_target_depth();
            }
        }
        self.last_arrival = Some(now);
        self.last_ts_us = Some(pkt.capture_ts_us);

        let seq = pkt.seq_num;
        match self.next_seq {
            None => {
                self.next_seq = Some(seq);
            }
            Some(expected) => {
                let diff = seq_diff(seq, expected);
                if diff < 0 {
                    // Late packet (already played out); drop.
                    return;
                }
                if diff >= JITTER_SLOTS as i32 {
                    // Large sequence jump (e.g. client restarted): resync ring cleanly.
                    for slot in &mut self.slots {
                        *slot = None;
                    }
                    self.next_seq = Some(seq);
                    self.primed = false;
                }
            }
        }

        let idx = (seq as usize) % JITTER_SLOTS;
        self.slots[idx] = Some(JitterSlot { seq, packet: pkt });

        if !self.primed && self.buffered_frames() >= self.target_frames {
            self.primed = true;
        }
    }

    fn adapt_target_depth(&mut self) {
        let base = match self.link_kind {
            MicLinkKind::Usb => TARGET_FRAMES_USB,
            MicLinkKind::Wifi => TARGET_FRAMES_WIFI,
        };
        let extra = (self.jitter_ms_est / 10.0).ceil() as usize;
        self.target_frames = (base + extra).clamp(base, MAX_ADAPTIVE_TARGET_FRAMES);
    }

    fn take_slot(&mut self, seq: u16) -> Option<AudioPacket> {
        let idx = (seq as usize) % JITTER_SLOTS;
        let matches = self.slots[idx].as_ref().is_some_and(|s| s.seq == seq);
        if matches {
            self.slots[idx].take().map(|s| s.packet)
        } else {
            None
        }
    }

    fn peek_slot(&self, seq: u16) -> Option<&AudioPacket> {
        let idx = (seq as usize) % JITTER_SLOTS;
        self.slots[idx]
            .as_ref()
            .filter(|s| s.seq == seq)
            .map(|s| &s.packet)
    }

    /// Pops and decodes the next 10 ms (480 samples) mono `f32` frame into `out`.
    ///
    /// Priority order:
    /// 1. Packet `N` present -> DTX silence (`0.0`, adjusting buffer depth clicklessly) or normal Opus decode.
    /// 2. Packet `N` missing, packet `N + 1` present with FEC -> Opus In-band FEC (`decode_fec = true`).
    /// 3. Packet `N` missing, no FEC -> Opus PLC (up to 5 frames, then `0.0` silence).
    pub fn pop_frame(&mut self, out: &mut [f32; MIC_FRAME_SAMPLES]) -> DecodeOutcome {
        out.fill(0.0);

        if !self.primed {
            self.update_vu(out);
            return DecodeOutcome::DtxSilence;
        }
        let Some(seq) = self.next_seq else {
            self.update_vu(out);
            return DecodeOutcome::DtxSilence;
        };

        self.window_expected = self.window_expected.saturating_add(1);

        // 1. Direct packet N available.
        if self.peek_slot(seq).is_some_and(|p| p.is_dtx_silence()) {
            let cur_fill = self.buffered_frames();
            if cur_fill < self.target_frames && !self.dtx_expanded {
                // Expand clicklessly during DTX silence: emit 10 ms of 0.0 while keeping `seq`
                // queued so buffer depth climbs toward `target_frames`.
                self.dtx_expanded = true;
                self.consecutive_plc = 0;
                self.update_vu(out);
                return DecodeOutcome::DtxSilence;
            }
            let _ = self.take_slot(seq);
            self.dtx_expanded = false;
            self.consecutive_plc = 0;
            if cur_fill > self.target_frames {
                // Contract clicklessly during DTX silence: drop 1 extra buffered DTX slot.
                let next_s = seq.wrapping_add(1);
                if self.peek_slot(next_s).is_some_and(|p| p.is_dtx_silence()) {
                    let _ = self.take_slot(next_s);
                    self.next_seq = Some(seq.wrapping_add(2));
                } else {
                    self.next_seq = Some(next_s);
                }
            } else {
                self.next_seq = Some(seq.wrapping_add(1));
            }
            self.update_vu(out);
            return DecodeOutcome::DtxSilence;
        }

        if let Some(pkt) = self.take_slot(seq) {
            self.consecutive_plc = 0;
            self.dtx_expanded = false;
            self.next_seq = Some(seq.wrapping_add(1));
            match self.decoder.decode_float(&pkt.payload, out, false) {
                Ok(n) => {
                    sanitize_slice(&mut out[..n.min(MIC_FRAME_SAMPLES)]);
                    self.update_vu(out);
                    return DecodeOutcome::Normal;
                }
                Err(_) => {
                    // Corrupted payload: fall back to PLC.
                    let _ = self.decoder.decode_float(&[], out, false);
                    sanitize_slice(out);
                    self.update_vu(out);
                    return DecodeOutcome::Plc;
                }
            }
        }

        // Packet N is missing.
        self.window_lost = self.window_lost.saturating_add(1);
        let next_s = seq.wrapping_add(1);

        // 2. Try In-band FEC from packet N + 1 (without consuming N + 1).
        if let Some(next_pkt) = self.peek_slot(next_s) {
            if !next_pkt.is_dtx_silence() && (next_pkt.has_fec() || self.link_kind == MicLinkKind::Wifi)
            {
                let payload = next_pkt.payload.clone();
                if let Ok(n) = self.decoder.decode_float(&payload, out, true) {
                    self.consecutive_plc = 0;
                    self.next_seq = Some(next_s);
                    sanitize_slice(&mut out[..n.min(MIC_FRAME_SAMPLES)]);
                    self.update_vu(out);
                    return DecodeOutcome::InBandFec;
                }
            }
        }

        // 3. Fall back to Opus PLC, or silence after sustained loss / stream end.
        self.next_seq = Some(next_s);
        self.consecutive_plc = self.consecutive_plc.saturating_add(1);
        if self.consecutive_plc <= MAX_CONSECUTIVE_PLC {
            if self.decoder.decode_float(&[], out, false).is_ok() {
                sanitize_slice(out);
                self.update_vu(out);
                return DecodeOutcome::Plc;
            }
        } else if self.buffered_frames() == 0 {
            // Stream went silent / disconnected; unprime so next burst re-primes cleanly.
            self.primed = false;
            self.next_seq = None;
        }

        out.fill(0.0);
        self.update_vu(out);
        DecodeOutcome::DtxSilence
    }

    /// Emits `MicTelemetry` every 1.5 s (within 1–2 s) for Wi-Fi dynamic Opus FEC tuning.
    pub fn poll_telemetry(&mut self, now: Instant) -> Option<MicTelemetry> {
        if now.saturating_duration_since(self.window_start) < TELEMETRY_INTERVAL {
            return None;
        }
        let loss_permille = if self.window_expected > 0 {
            ((self.window_lost as u64 * 1000) / self.window_expected as u64).min(1000) as u16
        } else {
            0
        };
        let jitter_ms = self.jitter_ms();
        self.window_start = now;
        self.window_expected = 0;
        self.window_lost = 0;
        Some(MicTelemetry {
            loss_permille,
            jitter_ms,
        })
    }

    fn update_vu(&mut self, frame: &[f32]) {
        let mut sum_sq = 0.0f32;
        let mut peak = 0.0f32;
        for &s in frame {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            sum_sq += s * s;
        }
        let rms = if frame.is_empty() {
            0.0
        } else {
            (sum_sq / frame.len() as f32).sqrt()
        };
        // Blend RMS and peak for a responsive, readable GUI VU bar in 0.0..=1.0.
        let instant_vu = (rms * 0.7 + peak * 0.3).clamp(0.0, 1.0);
        if instant_vu >= self.vu_level {
            self.vu_level = instant_vu;
        } else {
            self.vu_level = (self.vu_level * 0.82 + instant_vu * 0.18).clamp(0.0, 1.0);
        }
    }
}

fn sanitize_slice(samples: &mut [f32]) {
    for s in samples.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
        } else {
            *s = s.clamp(-1.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rv_proto::{
        AUDIO_CHANNELS_RATE_MONO_48K, AUDIO_FLAG_DTX_SILENCE, AUDIO_FLAG_HAS_FEC,
    };

    fn encode_mono_tone(enc: &mut opus::Encoder, frame_idx: usize) -> Vec<u8> {
        let mut pcm = [0.0f32; MIC_FRAME_SAMPLES];
        for (i, s) in pcm.iter_mut().enumerate() {
            let n = (frame_idx * MIC_FRAME_SAMPLES + i) as f32;
            *s = (n * 2.0 * std::f32::consts::PI * 500.0 / 48_000.0).sin() * 0.5;
        }
        let mut out = vec![0u8; 400];
        let len = enc.encode_float(&pcm, &mut out).unwrap();
        out.truncate(len);
        out
    }

    fn make_pkt(seq: u16, ts_us: u32, flags: u8, payload: Vec<u8>) -> AudioPacket {
        AudioPacket {
            seq_num: seq,
            capture_ts_us: ts_us,
            duration_ms: 10,
            channels_rate: AUDIO_CHANNELS_RATE_MONO_48K | flags,
            payload,
        }
    }

    #[test]
    fn jitter_buffer_orders_packets_and_handles_u16_wraparound() {
        let mut enc =
            opus::Encoder::new(MIC_SAMPLE_RATE, opus::Channels::Mono, opus::Application::LowDelay)
                .unwrap();
        let mut rx = MicReceiver::new(MicLinkKind::Usb).unwrap();
        let t0 = Instant::now();

        // Push out-of-order across u16::MAX wrap-around: 65535, 65534, 1, 0.
        let p_65534 = make_pkt(65534, 10_000, 0, encode_mono_tone(&mut enc, 0));
        let p_65535 = make_pkt(65535, 20_000, 0, encode_mono_tone(&mut enc, 1));
        let p_0 = make_pkt(0, 30_000, 0, encode_mono_tone(&mut enc, 2));
        let p_1 = make_pkt(1, 40_000, 0, encode_mono_tone(&mut enc, 3));

        rx.push_packet(p_65534, t0);
        rx.push_packet(p_0, t0 + Duration::from_millis(10));
        rx.push_packet(p_65535, t0 + Duration::from_millis(20));
        rx.push_packet(p_1, t0 + Duration::from_millis(30));

        assert_eq!(rx.buffered_frames(), 4);
        let mut out = [0.0f32; MIC_FRAME_SAMPLES];
        for _ in 0..4 {
            assert_eq!(rx.pop_frame(&mut out), DecodeOutcome::Normal);
            assert!(out.iter().all(|s| s.is_finite()));
        }
        assert_eq!(rx.buffered_frames(), 0);
        assert!(rx.vu_level() > 0.01);
    }

    #[test]
    fn fec_and_plc_fallback_paths() {
        let mut enc =
            opus::Encoder::new(MIC_SAMPLE_RATE, opus::Channels::Mono, opus::Application::Voip)
                .unwrap();
        enc.set_inband_fec(true).unwrap();
        enc.set_packet_loss_perc(20).unwrap();

        let mut rx = MicReceiver::new(MicLinkKind::Wifi).unwrap();
        let t0 = Instant::now();

        // Seq 10 present, Seq 11 MISSING, Seq 12 present (with FEC flag), Seq 13 MISSING.
        let p10 = make_pkt(10, 10_000, AUDIO_FLAG_HAS_FEC, encode_mono_tone(&mut enc, 0));
        let _p11 = encode_mono_tone(&mut enc, 1);
        let p12 = make_pkt(12, 30_000, AUDIO_FLAG_HAS_FEC, encode_mono_tone(&mut enc, 2));

        rx.push_packet(p10, t0);
        rx.push_packet(p12, t0 + Duration::from_millis(20));

        let mut out = [0.0f32; MIC_FRAME_SAMPLES];
        assert_eq!(rx.pop_frame(&mut out), DecodeOutcome::Normal); // seq 10
        assert_eq!(rx.pop_frame(&mut out), DecodeOutcome::InBandFec); // seq 11 recovered from 12
        assert_eq!(rx.pop_frame(&mut out), DecodeOutcome::Normal); // seq 12 still intact
        assert_eq!(rx.pop_frame(&mut out), DecodeOutcome::Plc); // seq 13 missing, no 14 -> PLC
    }

    #[test]
    fn dtx_silence_outputs_zeros_and_contracts_buffer() {
        let mut rx = MicReceiver::new(MicLinkKind::Usb).unwrap();
        let t0 = Instant::now();
        // Push 4 DTX silence frames (target on USB = 1).
        for i in 0..4u16 {
            let pkt = make_pkt(i, i as u32 * 10_000, AUDIO_FLAG_DTX_SILENCE, vec![0u8]);
            rx.push_packet(pkt, t0 + Duration::from_millis(i as u64 * 10));
        }
        assert_eq!(rx.buffered_frames(), 4);

        let mut out = [1.0f32; MIC_FRAME_SAMPLES];
        let outcome = rx.pop_frame(&mut out);
        assert_eq!(outcome, DecodeOutcome::DtxSilence);
        assert!(out.iter().all(|&s| s == 0.0));
        // Contraction dropped 1 extra DTX frame (2 consumed out of 4 => 2 left).
        assert_eq!(rx.buffered_frames(), 2);
    }

    #[test]
    fn telemetry_reports_loss_permille_after_window() {
        let mut rx = MicReceiver::new(MicLinkKind::Wifi).unwrap();
        let t0 = Instant::now();
        // Prime with 2 DTX packets at seq 0 and seq 2 (seq 1 missing).
        rx.push_packet(make_pkt(0, 0, AUDIO_FLAG_DTX_SILENCE, vec![0]), t0);
        rx.push_packet(
            make_pkt(2, 20_000, AUDIO_FLAG_DTX_SILENCE, vec![0]),
            t0 + Duration::from_millis(20),
        );
        let mut out = [0.0f32; MIC_FRAME_SAMPLES];
        let _ = rx.pop_frame(&mut out); // seq 0 (hit)
        let _ = rx.pop_frame(&mut out); // seq 1 (miss)
        let _ = rx.pop_frame(&mut out); // seq 2 (hit)
        assert!(rx.poll_telemetry(t0 + Duration::from_millis(500)).is_none());
        let telem = rx
            .poll_telemetry(t0 + Duration::from_millis(1600))
            .expect("telemetry should fire after 1.5s");
        // 1 lost out of 3 expected => 333 permille.
        assert_eq!(telem.loss_permille, 333);
    }
}
