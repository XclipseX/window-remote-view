//! Virtual Microphone MVP (Phase 1) host pipeline (`crates/host-win/src/mic/`).
//!
//! Combines:
//! - [`device_guard`]: 3-layer VB-CABLE protection (default playback snapshot, auto-restore via
//!   `IPolicyConfig`, and hard-blacklist in downlink `LoopbackCapture`).
//! - [`virtual_mic_sink`]: `VirtualMicSink` trait + `WasapiCableSink` (VB-CABLE) + registry
//!   `MaxLatency` detection.
//! - [`mic_receiver`]: 32-slot Adaptive Jitter Buffer + Opus mono 48 kHz decoder (FEC/PLC/DTX) +
//!   VU meter + periodic `MicTelemetry`.
//! - [`drift_compensator`]: 20 s LPF + ±500 ppm PI controller + zero-alloc Catmull-Rom cubic
//!   micro-resampler.
//! - [`source_arbiter`]: Single Active Mic Source (`--both` USB > LAN) + 10 ms failover crossfade.

pub mod device_guard;
pub mod drift_compensator;
pub mod mic_receiver;
pub mod source_arbiter;
pub mod virtual_mic_sink;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rv_proto::{
    AudioPacket, MicAecMode, MicConfig, MicInputKind, MicState, MicStateKind, MicTelemetry,
};
use serde_json::{json, Value};

use crate::mic::drift_compensator::{DriftCompensator, NOMINAL_FRAME_DT_SECS};
use crate::mic::mic_receiver::{MicLinkKind, MicReceiver};
use crate::mic::source_arbiter::{MicSourceArbiter, MicSourceLink, MicSourceMode};
use crate::mic::virtual_mic_sink::{
    detect_vbcable_status, NullMicSink, VbCableStatus, VirtualMicSink, WasapiCableSink,
};

pub const MIC_SAMPLE_RATE: u32 = 48_000;
pub const MIC_CHANNELS: usize = 1;
/// 10 ms @ 48 kHz mono.
pub const MIC_FRAME_SAMPLES: usize = 480;
pub const MIC_FRAME_MS: u8 = 10;

/// Host status snapshot for the `status.mic` JSON object (Contract D).
#[derive(Debug, Clone, PartialEq)]
pub struct MicStatusSnapshot {
    pub mode: String,
    pub active_source: String,
    pub muted: bool,
    pub aec_mode: String,
    pub client_state: String,
    pub input_kind: String,
    pub message: String,
    pub vu_level: f32,
    pub jitter_ms: u16,
    pub loss_permille: u16,
    pub vbcable_installed: bool,
    pub vbcable_max_latency_samples: u32,
    pub vbcable_latency_warning: bool,
}

impl Default for MicStatusSnapshot {
    fn default() -> Self {
        Self {
            mode: MicSourceMode::Off.as_str().to_string(),
            active_source: "none".to_string(),
            muted: false,
            aec_mode: "software".to_string(),
            client_state: "off".to_string(),
            input_kind: "speaker_phone".to_string(),
            message: String::new(),
            vu_level: 0.0,
            jitter_ms: 0,
            loss_permille: 0,
            vbcable_installed: false,
            vbcable_max_latency_samples: 0,
            vbcable_latency_warning: false,
        }
    }
}

impl MicStatusSnapshot {
    /// Serializes to the exact Contract D `status.mic` JSON object.
    pub fn to_json(&self) -> Value {
        let vu_rounded = ((self.vu_level.clamp(0.0, 1.0) as f64) * 1000.0).round() / 1000.0;
        json!({
            "mode": self.mode,
            "active_source": self.active_source,
            "muted": self.muted,
            "aec_mode": self.aec_mode,
            "client_state": self.client_state,
            "input_kind": self.input_kind,
            "message": self.message,
            "vu_level": vu_rounded,
            "jitter_ms": self.jitter_ms,
            "loss_permille": self.loss_permille,
            "vbcable_installed": self.vbcable_installed,
            "vbcable_max_latency_samples": self.vbcable_max_latency_samples,
            "vbcable_latency_warning": self.vbcable_latency_warning,
        })
    }
}

pub fn aec_mode_to_str(m: MicAecMode) -> &'static str {
    match m {
        MicAecMode::SoftwareAec3 => "software",
        MicAecMode::HardwareVoiceComm => "hardware",
        MicAecMode::Off => "off",
    }
}

pub fn aec_mode_from_str(s: &str) -> Option<MicAecMode> {
    match s {
        "software" => Some(MicAecMode::SoftwareAec3),
        "hardware" => Some(MicAecMode::HardwareVoiceComm),
        "off" => Some(MicAecMode::Off),
        _ => None,
    }
}

pub fn client_state_to_str(state: u8) -> &'static str {
    match MicStateKind::from_u8(state) {
        Some(MicStateKind::Off) => "off",
        Some(MicStateKind::Active) => "active",
        Some(MicStateKind::Muted) => "muted",
        Some(MicStateKind::PausedByOs) => "paused_by_os",
        Some(MicStateKind::Error) => "error",
        None => "off",
    }
}

pub fn input_kind_to_str(kind: u8) -> &'static str {
    match MicInputKind::from_u8(kind) {
        Some(MicInputKind::SpeakerPhone) => "speaker_phone",
        Some(MicInputKind::Headset) => "headset",
        None => "speaker_phone",
    }
}

enum MicWorkerMsg {
    Packet {
        source: MicSourceLink,
        pkt: AudioPacket,
        at: Instant,
    },
    ActiveChanged {
        active: Option<MicSourceLink>,
        muted: bool,
        failover_fade: Option<[f32; MIC_FRAME_SAMPLES]>,
    },
}

struct MicSharedState {
    arbiter: MicSourceArbiter,
    client_state: String,
    input_kind: String,
    message: String,
    vu_level: f32,
    jitter_ms: u16,
    loss_permille: u16,
    vbcable: VbCableStatus,
    pending_telemetry: Option<(MicSourceLink, MicTelemetry)>,
    config_dirty: bool,
}

/// Thread-safe handle driving the host Virtual Microphone pipeline from `engine.rs` / `multi.rs`.
pub struct MicRuntime {
    state: Arc<Mutex<MicSharedState>>,
    tx: SyncSender<MicWorkerMsg>,
    stop: Arc<AtomicBool>,
}

impl MicRuntime {
    /// Spawns the dedicated 10 ms real-time mic decode/resample/render worker thread.
    pub fn start(stop: Arc<AtomicBool>) -> Self {
        let vbcable = detect_vbcable_status();
        let state = Arc::new(Mutex::new(MicSharedState {
            arbiter: MicSourceArbiter::new(),
            client_state: "off".to_string(),
            input_kind: "speaker_phone".to_string(),
            message: String::new(),
            vu_level: 0.0,
            jitter_ms: 0,
            loss_permille: 0,
            vbcable,
            pending_telemetry: None,
            config_dirty: false,
        }));
        let (tx, rx) = mpsc::sync_channel::<MicWorkerMsg>(128);
        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let _ = std::thread::Builder::new()
            .name("rv-mic-rx".into())
            .spawn(move || mic_worker_loop(rx, worker_state, worker_stop));
        Self { state, tx, stop }
    }

    /// Applies a `set_mic` control command from the GUI.
    pub fn apply_set_mic(
        &self,
        mode: Option<&str>,
        muted: Option<bool>,
        aec: Option<&str>,
    ) -> bool {
        let mode_parsed = mode.and_then(MicSourceMode::from_str_opt);
        let aec_parsed = aec.and_then(aec_mode_from_str);
        let (changed, active, cur_muted, fade) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let changed = st.arbiter.update_settings(mode_parsed, muted, aec_parsed);
            if changed {
                st.config_dirty = true;
            }
            let mut fade_buf = [0.0f32; MIC_FRAME_SAMPLES];
            let fade = st
                .arbiter
                .take_failover_fade_frame(&mut fade_buf)
                .then_some(fade_buf);
            (changed, st.arbiter.active_source(), st.arbiter.muted(), fade)
        };
        if changed || fade.is_some() {
            let _ = self.tx.try_send(MicWorkerMsg::ActiveChanged {
                active,
                muted: cur_muted,
                failover_fade: fade,
            });
        }
        changed
    }

    /// Notifies the arbiter that `link` connected or disconnected.
    pub fn set_link_connected(&self, link: MicSourceLink, connected: bool) -> bool {
        let (changed, active, muted, fade) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let changed = st.arbiter.set_link_connected(link, connected);
            if changed {
                st.config_dirty = true;
                if st.arbiter.active_source().is_none() {
                    st.client_state = "off".to_string();
                    st.message.clear();
                    st.vu_level = 0.0;
                }
            }
            let mut fade_buf = [0.0f32; MIC_FRAME_SAMPLES];
            let fade = st
                .arbiter
                .take_failover_fade_frame(&mut fade_buf)
                .then_some(fade_buf);
            (changed, st.arbiter.active_source(), st.arbiter.muted(), fade)
        };
        if changed || fade.is_some() {
            let _ = self.tx.try_send(MicWorkerMsg::ActiveChanged {
                active,
                muted,
                failover_fade: fade,
            });
        }
        changed
    }

    /// Returns `true` (and clears the dirty flag) when clients need a fresh `MicConfig`.
    pub fn take_config_dirty(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let d = st.config_dirty;
        st.config_dirty = false;
        d
    }

    /// Returns the `MicConfig` that should be sent to `link`.
    pub fn mic_config_for(&self, link: MicSourceLink) -> MicConfig {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.arbiter.mic_config_for(link)
    }

    /// Enqueues an incoming uplink `AudioPacket` from `source`.
    pub fn push_audio(&self, source: MicSourceLink, pkt: AudioPacket) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        if let Err(TrySendError::Full(_)) = self.tx.try_send(MicWorkerMsg::Packet {
            source,
            pkt,
            at: Instant::now(),
        }) {
            // Real-time audio: drop oldest/excess rather than stalling the session thread.
        }
    }

    /// Records a `MicState` report received from a client.
    pub fn on_client_state(&self, source: MicSourceLink, state: MicState) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.arbiter.active_source().is_none() || st.arbiter.active_source() == Some(source) {
            st.client_state = client_state_to_str(state.state).to_string();
            st.input_kind = input_kind_to_str(state.input_kind).to_string();
            st.message = state.message;
        }
    }

    /// Takes a pending periodic `MicTelemetry` packet (emitted every ~1.5 s) if ready.
    pub fn take_telemetry(&self) -> Option<(MicSourceLink, MicTelemetry)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending_telemetry.take()
    }

    /// Builds a fresh `MicStatusSnapshot` matching Contract D.
    pub fn status_snapshot(&self) -> MicStatusSnapshot {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        MicStatusSnapshot {
            mode: st.arbiter.mode().as_str().to_string(),
            active_source: st.arbiter.active_source_str().to_string(),
            muted: st.arbiter.muted(),
            aec_mode: aec_mode_to_str(st.arbiter.aec_mode()).to_string(),
            client_state: st.client_state.clone(),
            input_kind: st.input_kind.clone(),
            message: st.message.clone(),
            vu_level: st.vu_level,
            jitter_ms: st.jitter_ms,
            loss_permille: st.loss_permille,
            vbcable_installed: st.vbcable.installed,
            vbcable_max_latency_samples: st.vbcable.max_latency_samples,
            vbcable_latency_warning: st.vbcable.latency_warning,
        }
    }

    /// Serializes the current mic status directly to JSON for `emit_status()`.
    pub fn status_json(&self) -> Value {
        self.status_snapshot().to_json()
    }
}

impl Drop for MicRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn open_sink_or_null() -> Box<dyn VirtualMicSink> {
    match WasapiCableSink::open() {
        Ok(sink) => Box::new(sink),
        Err(_) => Box::new(NullMicSink::new()),
    }
}

fn mic_worker_loop(
    rx: Receiver<MicWorkerMsg>,
    state: Arc<Mutex<MicSharedState>>,
    stop: Arc<AtomicBool>,
) {
    let mut receiver = match MicReceiver::new(MicLinkKind::Usb) {
        Ok(r) => r,
        Err(e) => {
            crate::control::log(
                crate::control::Level::Error,
                &format!("mic: failed to initialize Opus decoder ({e})"),
            );
            return;
        }
    };
    let mut drift = DriftCompensator::new(1.0);
    let mut sink: Box<dyn VirtualMicSink> = open_sink_or_null();
    let mut active_source: Option<MicSourceLink> = None;
    let mut muted = false;
    let mut pcm_frame = [0.0f32; MIC_FRAME_SAMPLES];
    let mut resampled = [0.0f32; MIC_FRAME_SAMPLES + 16];
    let mut last_tick = Instant::now();
    let mut last_vbcable_probe = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // Drain pending control/packet messages.
        let wait = if active_source.is_some() {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(25)
        };
        match rx.recv_timeout(wait) {
            Ok(msg) => {
                handle_worker_msg(
                    msg,
                    &mut active_source,
                    &mut muted,
                    &mut receiver,
                    &mut drift,
                    &mut sink,
                );
                while let Ok(more) = rx.try_recv() {
                    handle_worker_msg(
                        more,
                        &mut active_source,
                        &mut muted,
                        &mut receiver,
                        &mut drift,
                        &mut sink,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // Periodically refresh VB-CABLE installation / MaxLatency status every 5 s while idle.
        if last_vbcable_probe.elapsed() >= Duration::from_secs(5) {
            last_vbcable_probe = Instant::now();
            let probe = detect_vbcable_status();
            let reopen_needed = probe.installed && sink.backend_name() == "null";
            if let Ok(mut st) = state.lock() {
                st.vbcable = probe;
            }
            if reopen_needed {
                sink = open_sink_or_null();
            }
        }

        // 10 ms playout cadence while a mic source is active.
        if active_source.is_some() && last_tick.elapsed() >= Duration::from_millis(MIC_FRAME_MS as u64) {
            let now = Instant::now();
            last_tick = now;
            let _outcome = receiver.pop_frame(&mut pcm_frame);
            if muted {
                pcm_frame.fill(0.0);
            }
            drift.set_target_fill(receiver.target_frames() as f64);
            drift.update_fill(receiver.buffered_frames() as f64, NOMINAL_FRAME_DT_SECS);
            let out_len = drift.process_frame(&pcm_frame, &mut resampled);

            if out_len > 0 {
                let last_s = resampled[out_len - 1];
                if let Ok(mut st) = state.lock() {
                    st.arbiter.note_last_sample(last_s);
                }
                if sink.write_pcm(&resampled[..out_len]).is_err() {
                    // Device invalidated or disconnected: reopen cleanly on next frame.
                    sink = open_sink_or_null();
                }
            }

            let vu = if muted { 0.0 } else { receiver.vu_level() };
            let jitter_ms = receiver.jitter_ms();
            let telem = receiver.poll_telemetry(now);
            if let Ok(mut st) = state.lock() {
                st.vu_level = vu;
                st.jitter_ms = jitter_ms;
                if let Some(t) = telem {
                    st.loss_permille = t.loss_permille;
                    if let Some(src) = active_source {
                        st.pending_telemetry = Some((src, t));
                    }
                }
            }
        }
    }
}

fn handle_worker_msg(
    msg: MicWorkerMsg,
    active_source: &mut Option<MicSourceLink>,
    muted: &mut bool,
    receiver: &mut MicReceiver,
    drift: &mut DriftCompensator,
    sink: &mut Box<dyn VirtualMicSink>,
) {
    match msg {
        MicWorkerMsg::Packet { source, pkt, at } => {
            if *active_source == Some(source) {
                receiver.push_packet(pkt, at);
            }
        }
        MicWorkerMsg::ActiveChanged {
            active,
            muted: new_muted,
            failover_fade,
        } => {
            if let Some(fade_frame) = failover_fade {
                let _ = sink.write_pcm(&fade_frame);
            }
            if *active_source != active {
                *active_source = active;
                receiver.reset();
                drift.reset();
                if let Some(src) = active {
                    let lk = match src {
                        MicSourceLink::Usb => MicLinkKind::Usb,
                        MicSourceLink::Lan => MicLinkKind::Wifi,
                    };
                    receiver.set_link_kind(lk);
                }
            }
            *muted = new_muted;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_snapshot_json_matches_contract_d() {
        let snap = MicStatusSnapshot {
            mode: "auto".into(),
            active_source: "usb".into(),
            muted: false,
            aec_mode: "software".into(),
            client_state: "active".into(),
            input_kind: "speaker_phone".into(),
            message: String::new(),
            vu_level: 0.425,
            jitter_ms: 8,
            loss_permille: 12,
            vbcable_installed: true,
            vbcable_max_latency_samples: 7168,
            vbcable_latency_warning: true,
        };
        let v = snap.to_json();
        assert_eq!(v["mode"], "auto");
        assert_eq!(v["active_source"], "usb");
        assert_eq!(v["muted"], false);
        assert_eq!(v["aec_mode"], "software");
        assert_eq!(v["client_state"], "active");
        assert_eq!(v["input_kind"], "speaker_phone");
        assert_eq!(v["message"], "");
        assert_eq!(v["vu_level"], 0.425);
        assert_eq!(v["jitter_ms"], 8);
        assert_eq!(v["loss_permille"], 12);
        assert_eq!(v["vbcable_installed"], true);
        assert_eq!(v["vbcable_max_latency_samples"], 7168);
        assert_eq!(v["vbcable_latency_warning"], true);
    }
}
