//! Unified downlink + uplink audio DSP pipeline for Android Virtual Microphone.
//!
//! * **Downlink (Host -> Android speaker):** Decodes incoming 48 kHz stereo Opus
//!   packets in Rust, feeds 10 ms (480 samples/channel) render frames into
//!   `sonora` (`AudioProcessing::process_render_f32`) as the AEC3 far-end
//!   reference, and returns s16le PCM bytes (`codec = 0`) for Kotlin's
//!   `AudioTrack` (`USAGE_MEDIA`), preserving Samsung's stereo / 4-speaker AKG
//!   audio path without switching to `MODE_IN_COMMUNICATION`.
//! * **Uplink (Android mic -> Host):** Buffers 48 kHz mono `i16` PCM from Kotlin
//!   in a lock-free `ringbuf::HeapRb`, processes 10 ms (480-sample) frames
//!   through `sonora` (AEC3 + NS + AGC2 + HPF; automatically bypassing AEC when
//!   a headset is connected or `aec_mode != SoftwareAec3`), encodes with
//!   `opus::Encoder` (VOIP + FEC + DTX on Wi-Fi, LowDelay on USB), and emits
//!   `rv_proto::AudioPacket`s with the Contract A `channels_rate` flags.

use std::time::Instant;

use ringbuf::traits::{Consumer, Observer, Producer};
use ringbuf::HeapRb;
use rv_proto::{
    AudioPacket, MicAecMode, MicConfig, MicTelemetry, AUDIO_CHANNELS_RATE_MONO_48K,
    AUDIO_FLAG_DTX_SILENCE, AUDIO_FLAG_HAS_FEC, MAX_AUDIO_PAYLOAD,
};
use sonora::config::{EchoCanceller, GainController2, HighPassFilter, NoiseSuppression};
use sonora::{AudioProcessing, Config as SonoraConfig, StreamConfig};

/// Sample rate shared by downlink playback, AEC3, and uplink microphone.
pub const SAMPLE_RATE: u32 = 48_000;
/// 10 ms frame size at 48 kHz (required by WebRTC AEC3 / `sonora`).
pub const FRAME_SAMPLES: usize = 480;
/// Frame duration in milliseconds encoded in `AudioPacket::duration_ms`.
pub const FRAME_DURATION_MS: u8 = 10;
/// Stereo channel count for downlink playback and AEC3 render reference.
pub const STEREO_CHANNELS: usize = 2;
/// Maximum Opus frame size per channel (120 ms @ 48 kHz) for safe decoding.
const MAX_DECODE_SAMPLES_PER_CH: usize = 5_760;
/// Approximate Android `AudioTrack` (`PERFORMANCE_MODE_LOW_LATENCY`) render delay.
pub const DEFAULT_AEC_DELAY_MS: i32 = 20;
/// Default uplink Opus bitrate (kbps) on Wi-Fi (`low_delay == false`).
pub const DEFAULT_WIFI_BITRATE_KBPS: u16 = 48;
/// Default uplink Opus bitrate (kbps) on USB (`low_delay == true`).
pub const DEFAULT_USB_BITRATE_KBPS: u16 = 64;
/// Upper bound on expected packet loss percentage passed to `OPUS_SET_PACKET_LOSS_PERC`.
pub const MAX_PACKET_LOSS_PERC: i32 = 25;
/// Opus DTX comfort-noise / silence packets are at most 2 bytes.
pub const DTX_MAX_PAYLOAD_BYTES: usize = 2;
/// Ring buffer capacity (160 ms of 48 kHz mono mic PCM).
const MIC_RINGBUF_CAPACITY: usize = FRAME_SAMPLES * 16;
/// Maximum silence render frames fed in a single idle catch-up call.
const MAX_IDLE_RENDER_FRAMES: usize = 4;

/// Returns `true` when software AEC3 should be active.
///
/// Automatically bypassed when a headset is connected, when AEC is disabled
/// (`MicAecMode::Off`), or when Android's hardware voice-comm AEC is selected
/// (`MicAecMode::HardwareVoiceComm`).
pub fn should_run_software_aec(aec_mode: u8, is_headset: bool) -> bool {
    !is_headset && aec_mode == MicAecMode::SoftwareAec3.as_u8()
}

/// Returns `true` when the `sonora` capture pipeline (NS + AGC2 + HPF, plus AEC3
/// when not on headset) should process uplink mic frames.
pub fn should_run_apm_capture(aec_mode: u8) -> bool {
    aec_mode == MicAecMode::SoftwareAec3.as_u8()
}

/// Builds a `sonora::Config` for the current `aec_mode` and audio route.
pub fn build_sonora_config(aec_mode: u8, is_headset: bool) -> SonoraConfig {
    if should_run_apm_capture(aec_mode) {
        SonoraConfig {
            echo_canceller: should_run_software_aec(aec_mode, is_headset)
                .then(EchoCanceller::default),
            noise_suppression: Some(NoiseSuppression::default()),
            gain_controller2: Some(GainController2::default()),
            high_pass_filter: Some(HighPassFilter::default()),
            ..SonoraConfig::default()
        }
    } else {
        // HardwareVoiceComm relies on Android's platform VOICE_COMMUNICATION DSP;
        // Off disables all software DSP.
        SonoraConfig::default()
    }
}

/// Converts host-reported `loss_permille` (`0..=1000`) to `OPUS_SET_PACKET_LOSS_PERC`
/// clamped to `0..=25`.
pub fn packet_loss_perc_from_permille(loss_permille: u16) -> i32 {
    (i32::from(loss_permille) / 10).clamp(0, MAX_PACKET_LOSS_PERC)
}

/// Resolves the uplink Opus encoder bitrate in bits per second from `MicConfig`.
pub fn effective_bitrate_bps(cfg: &MicConfig) -> i32 {
    let kbps = if cfg.bitrate_kbps > 0 {
        cfg.bitrate_kbps
    } else if cfg.low_delay {
        DEFAULT_USB_BITRATE_KBPS
    } else {
        DEFAULT_WIFI_BITRATE_KBPS
    };
    (i32::from(kbps) * 1_000).clamp(6_000, 510_000)
}

/// Returns whether in-band FEC is active for `cfg` (disabled in USB `low_delay` mode).
pub fn effective_fec(cfg: &MicConfig) -> bool {
    !cfg.low_delay && cfg.fec
}

/// Detects Opus DTX silence frames from either the encoder's `OPUS_GET_IN_DTX`
/// status or the RFC 6716 / libopus <= 2-byte packet length rule.
pub fn is_dtx_packet(encoded_len: usize, encoder_in_dtx: bool) -> bool {
    encoder_in_dtx || encoded_len <= DTX_MAX_PAYLOAD_BYTES
}

/// Builds the uplink `AudioPacket::channels_rate` byte per Contract A.
pub fn build_uplink_channels_rate(is_dtx: bool, fec_enabled: bool) -> u8 {
    let mut cr = AUDIO_CHANNELS_RATE_MONO_48K;
    if is_dtx {
        cr |= AUDIO_FLAG_DTX_SILENCE;
    }
    if fec_enabled {
        cr |= AUDIO_FLAG_HAS_FEC;
    }
    cr
}

fn default_mic_config() -> MicConfig {
    MicConfig {
        enabled: false,
        bitrate_kbps: DEFAULT_WIFI_BITRATE_KBPS,
        low_delay: false,
        fec: true,
        dtx: true,
        aec_mode: MicAecMode::SoftwareAec3.as_u8(),
    }
}

/// Full-duplex audio DSP pipeline owned by the session worker thread.
pub struct AudioDspPipeline {
    downlink_decoder: Option<opus::Decoder>,
    uplink_encoder: Option<opus::Encoder>,
    encoder_low_delay: bool,
    apm: AudioProcessing,
    mic_config: MicConfig,
    is_headset: bool,
    packet_loss_perc: i32,
    mic_rb: HeapRb<i16>,
    uplink_seq: u16,
    start_instant: Instant,
    last_render_fed: Instant,
    // Pre-allocated scratch buffers (zero heap allocation in hot audio paths).
    dec_i16: Vec<i16>,
    pcm_bytes: Vec<u8>,
    render_l: [f32; FRAME_SAMPLES],
    render_r: [f32; FRAME_SAMPLES],
    render_out_l: [f32; FRAME_SAMPLES],
    render_out_r: [f32; FRAME_SAMPLES],
    capture_in: [f32; FRAME_SAMPLES],
    capture_out: [f32; FRAME_SAMPLES],
    opus_out: [u8; MAX_AUDIO_PAYLOAD],
    silence_480: [f32; FRAME_SAMPLES],
}

impl Default for AudioDspPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDspPipeline {
    /// Creates a new audio DSP pipeline configured for 48 kHz stereo render
    /// and 48 kHz mono capture. Never panics.
    pub fn new() -> Self {
        let downlink_decoder = match opus::Decoder::new(SAMPLE_RATE, opus::Channels::Stereo) {
            Ok(dec) => Some(dec),
            Err(e) => {
                log::warn!("failed to create downlink Opus decoder: {e}");
                None
            }
        };
        let mic_config = default_mic_config();
        let apm = AudioProcessing::builder()
            .config(build_sonora_config(mic_config.aec_mode, false))
            .capture_config(StreamConfig::new(48_000, 1))
            .render_config(StreamConfig::new(48_000, 2))
            .build();
        let now = Instant::now();
        Self {
            downlink_decoder,
            uplink_encoder: None,
            encoder_low_delay: false,
            apm,
            mic_config,
            is_headset: false,
            packet_loss_perc: 0,
            mic_rb: HeapRb::new(MIC_RINGBUF_CAPACITY),
            uplink_seq: 0,
            start_instant: now,
            last_render_fed: now,
            dec_i16: vec![0i16; MAX_DECODE_SAMPLES_PER_CH * STEREO_CHANNELS],
            pcm_bytes: Vec::with_capacity(FRAME_SAMPLES * STEREO_CHANNELS * 2),
            render_l: [0.0; FRAME_SAMPLES],
            render_r: [0.0; FRAME_SAMPLES],
            render_out_l: [0.0; FRAME_SAMPLES],
            render_out_r: [0.0; FRAME_SAMPLES],
            capture_in: [0.0; FRAME_SAMPLES],
            capture_out: [0.0; FRAME_SAMPLES],
            opus_out: [0u8; MAX_AUDIO_PAYLOAD],
            silence_480: [0.0; FRAME_SAMPLES],
        }
    }

    /// Returns the currently active `MicConfig`.
    pub fn mic_config(&self) -> &MicConfig {
        &self.mic_config
    }

    /// Returns whether the headset route bypass is currently active.
    pub fn is_headset(&self) -> bool {
        self.is_headset
    }

    /// Applies a new host [`MicConfig`], reconfiguring `sonora` and the uplink
    /// Opus encoder.
    pub fn apply_mic_config(&mut self, cfg: MicConfig) {
        let aec_changed = self.mic_config.aec_mode != cfg.aec_mode;
        self.mic_config = cfg;
        if aec_changed {
            self.apm
                .apply_config(build_sonora_config(self.mic_config.aec_mode, self.is_headset));
        }
        if self.mic_config.enabled {
            self.ensure_uplink_encoder();
        } else {
            self.mic_rb.clear();
        }
    }

    /// Updates the audio output route (`is_headset == true` bypasses software AEC3).
    pub fn set_headset_route(&mut self, is_headset: bool) {
        if self.is_headset != is_headset {
            self.is_headset = is_headset;
            self.apm
                .apply_config(build_sonora_config(self.mic_config.aec_mode, self.is_headset));
        }
    }

    /// Applies host-reported uplink telemetry, dynamically adjusting Opus
    /// `PACKET_LOSS_PERC` in Wi-Fi (`Voip`) mode.
    pub fn apply_mic_telemetry(&mut self, telem: MicTelemetry) {
        let loss_perc = packet_loss_perc_from_permille(telem.loss_permille);
        self.packet_loss_perc = loss_perc;
        if !self.mic_config.low_delay {
            if let Some(enc) = self.uplink_encoder.as_mut() {
                if let Err(e) = enc.set_packet_loss_perc(loss_perc) {
                    log::debug!("opus set_packet_loss_perc({loss_perc}) failed: {e}");
                }
            }
        }
    }

    /// Resets transient mic buffering when the session disconnects.
    pub fn reset_on_disconnect(&mut self) {
        self.mic_config.enabled = false;
        self.mic_rb.clear();
    }

    /// Decodes a downlink 48 kHz stereo Opus packet to s16le PCM bytes and feeds
    /// every 10 ms (480-sample) stereo block into `sonora` as the AEC3 render
    /// reference.
    ///
    /// Returns `None` if decoding fails so the caller can fall back to passing
    /// raw Opus (`codec = 1`) up to Kotlin.
    pub fn decode_downlink_and_feed_render(&mut self, opus_payload: &[u8]) -> Option<&[u8]> {
        let dec = self.downlink_decoder.as_mut()?;
        let samples_per_ch = match dec.decode(opus_payload, &mut self.dec_i16, false) {
            Ok(n) if n > 0 => n,
            Ok(_) => return None,
            Err(e) => {
                log::debug!("downlink Opus decode failed: {e}");
                return None;
            }
        };

        let total_samples = samples_per_ch * STEREO_CHANNELS;
        if total_samples > self.dec_i16.len() {
            return None;
        }

        // Feed 480-sample (10 ms) stereo chunks into AEC3 render reference.
        let mut frame_off = 0usize;
        while frame_off + FRAME_SAMPLES <= samples_per_ch {
            for i in 0..FRAME_SAMPLES {
                let idx = (frame_off + i) * STEREO_CHANNELS;
                self.render_l[i] = f32::from(self.dec_i16[idx]) / 32_768.0;
                self.render_r[i] = f32::from(self.dec_i16[idx + 1]) / 32_768.0;
            }
            if let Err(e) = self.apm.process_render_f32(
                &[&self.render_l[..], &self.render_r[..]],
                &mut [&mut self.render_out_l[..], &mut self.render_out_r[..]],
            ) {
                log::debug!("sonora process_render_f32 failed: {e:?}");
            }
            frame_off += FRAME_SAMPLES;
        }
        self.last_render_fed = Instant::now();

        // Pack interleaved stereo i16 PCM into little-endian bytes for AudioTrack.
        self.pcm_bytes.clear();
        self.pcm_bytes.reserve(total_samples * 2);
        for &s in &self.dec_i16[..total_samples] {
            self.pcm_bytes.extend_from_slice(&s.to_le_bytes());
        }
        Some(&self.pcm_bytes)
    }

    /// Feeds stereo silence (`0.0`) frames into `sonora` when downlink audio is
    /// idle so the AEC3 render clock keeps advancing smoothly.
    pub fn feed_render_silence_if_idle(&mut self) {
        if !self.mic_config.enabled {
            return;
        }
        let elapsed_ms = self.last_render_fed.elapsed().as_millis();
        if elapsed_ms < u128::from(FRAME_DURATION_MS) {
            return;
        }
        let frames = ((elapsed_ms / u128::from(FRAME_DURATION_MS)) as usize)
            .clamp(1, MAX_IDLE_RENDER_FRAMES);
        for _ in 0..frames {
            if let Err(e) = self.apm.process_render_f32(
                &[&self.silence_480[..], &self.silence_480[..]],
                &mut [&mut self.render_out_l[..], &mut self.render_out_r[..]],
            ) {
                log::debug!("sonora idle render silence failed: {e:?}");
                break;
            }
        }
        self.last_render_fed = Instant::now();
    }

    /// Pushes mono 48 kHz `i16` mic PCM from Kotlin, processes every complete
    /// 480-sample (10 ms) frame through `sonora` + `opus::Encoder`, and returns
    /// the resulting uplink [`AudioPacket`]s ready for `ClientSession::send_audio`.
    pub fn push_mic_pcm(&mut self, pcm16: &[i16]) -> Vec<AudioPacket> {
        if !self.mic_config.enabled || pcm16.is_empty() {
            return Vec::new();
        }
        self.ensure_uplink_encoder();

        // Push into ring buffer, dropping oldest samples if overflowing so
        // capture latency never accumulates.
        let mut offset = 0usize;
        while offset < pcm16.len() {
            let written = self.mic_rb.push_slice(&pcm16[offset..]);
            offset += written;
            if offset < pcm16.len() {
                let needed = (pcm16.len() - offset).min(MIC_RINGBUF_CAPACITY);
                self.mic_rb.skip(needed);
            }
        }

        let mut packets = Vec::new();
        let mut frame_i16 = [0i16; FRAME_SAMPLES];
        let run_apm = should_run_apm_capture(self.mic_config.aec_mode);
        let fec_enabled = effective_fec(&self.mic_config);

        while self.mic_rb.occupied_len() >= FRAME_SAMPLES {
            let popped = self.mic_rb.pop_slice(&mut frame_i16);
            if popped < FRAME_SAMPLES {
                break;
            }

            self.feed_render_silence_if_idle();

            for (dst, &src) in self.capture_in.iter_mut().zip(frame_i16.iter()) {
                *dst = f32::from(src) / 32_768.0;
            }

            let encode_input: &[f32] = if run_apm {
                if let Err(e) = self.apm.set_stream_delay_ms(DEFAULT_AEC_DELAY_MS) {
                    log::debug!("sonora set_stream_delay_ms failed: {e:?}");
                }
                match self.apm.process_capture_f32(
                    &[&self.capture_in[..]],
                    &mut [&mut self.capture_out[..]],
                ) {
                    Ok(()) => &self.capture_out[..],
                    Err(e) => {
                        log::debug!("sonora process_capture_f32 failed: {e:?}");
                        &self.capture_in[..]
                    }
                }
            } else {
                &self.capture_in[..]
            };

            let Some(enc) = self.uplink_encoder.as_mut() else {
                break;
            };
            match enc.encode_float(encode_input, &mut self.opus_out) {
                Ok(n) if n > 0 && n <= MAX_AUDIO_PAYLOAD => {
                    let encoder_in_dtx = enc.get_in_dtx().unwrap_or(false);
                    let is_dtx = is_dtx_packet(n, encoder_in_dtx);
                    let channels_rate = build_uplink_channels_rate(is_dtx, fec_enabled);
                    let capture_ts_us =
                        (self.start_instant.elapsed().as_micros() & u128::from(u32::MAX)) as u32;
                    let seq_num = self.uplink_seq;
                    self.uplink_seq = self.uplink_seq.wrapping_add(1);
                    packets.push(AudioPacket {
                        seq_num,
                        capture_ts_us,
                        duration_ms: FRAME_DURATION_MS,
                        channels_rate,
                        payload: self.opus_out[..n].to_vec(),
                    });
                }
                Ok(_) => {}
                Err(e) => {
                    log::debug!("uplink Opus encode failed: {e}");
                }
            }
        }

        packets
    }

    fn ensure_uplink_encoder(&mut self) {
        let need_recreate = self.uplink_encoder.is_none()
            || self.encoder_low_delay != self.mic_config.low_delay;
        if need_recreate {
            let app = if self.mic_config.low_delay {
                opus::Application::LowDelay
            } else {
                opus::Application::Voip
            };
            match opus::Encoder::new(SAMPLE_RATE, opus::Channels::Mono, app) {
                Ok(enc) => {
                    self.uplink_encoder = Some(enc);
                    self.encoder_low_delay = self.mic_config.low_delay;
                }
                Err(e) => {
                    log::warn!("failed to create uplink Opus encoder ({app:?}): {e}");
                    self.uplink_encoder = None;
                    return;
                }
            }
        }

        let Some(enc) = self.uplink_encoder.as_mut() else {
            return;
        };
        let bitrate = effective_bitrate_bps(&self.mic_config);
        let fec = effective_fec(&self.mic_config);
        let dtx = self.mic_config.dtx;
        let loss_perc = if self.mic_config.low_delay {
            0
        } else {
            self.packet_loss_perc
        };

        if let Err(e) = enc.set_bitrate(opus::Bitrate::Bits(bitrate)) {
            log::debug!("opus set_bitrate({bitrate}) failed: {e}");
        }
        if let Err(e) = enc.set_vbr(true) {
            log::debug!("opus set_vbr(true) failed: {e}");
        }
        if let Err(e) = enc.set_signal(opus::Signal::Voice) {
            log::debug!("opus set_signal(Voice) failed: {e}");
        }
        if let Err(e) = enc.set_inband_fec(fec) {
            log::debug!("opus set_inband_fec({fec}) failed: {e}");
        }
        if let Err(e) = enc.set_packet_loss_perc(loss_perc) {
            log::debug!("opus set_packet_loss_perc({loss_perc}) failed: {e}");
        }
        if let Err(e) = enc.set_dtx(dtx) {
            log::debug!("opus set_dtx({dtx}) failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_rate_flags_construction() {
        assert_eq!(build_uplink_channels_rate(false, false), 0x11);
        assert_eq!(build_uplink_channels_rate(false, true), 0x11 | 0x40);
        assert_eq!(build_uplink_channels_rate(true, false), 0x11 | 0x80);
        assert_eq!(build_uplink_channels_rate(true, true), 0x11 | 0x80 | 0x40);

        let pkt = AudioPacket {
            seq_num: 1,
            capture_ts_us: 100,
            duration_ms: 10,
            channels_rate: build_uplink_channels_rate(true, true),
            payload: vec![0xF8],
        };
        assert!(pkt.is_mono_48k());
        assert!(!pkt.is_stereo_48k());
        assert!(pkt.is_dtx_silence());
        assert!(pkt.has_fec());
    }

    #[test]
    fn packet_loss_clamping() {
        assert_eq!(packet_loss_perc_from_permille(0), 0);
        assert_eq!(packet_loss_perc_from_permille(9), 0);
        assert_eq!(packet_loss_perc_from_permille(10), 1);
        assert_eq!(packet_loss_perc_from_permille(55), 5);
        assert_eq!(packet_loss_perc_from_permille(250), 25);
        assert_eq!(packet_loss_perc_from_permille(500), 25);
        assert_eq!(packet_loss_perc_from_permille(u16::MAX), 25);
    }

    #[test]
    fn dtx_detection_logic() {
        assert!(is_dtx_packet(0, false));
        assert!(is_dtx_packet(1, false));
        assert!(is_dtx_packet(2, false));
        assert!(!is_dtx_packet(3, false));
        assert!(is_dtx_packet(40, true));
    }

    #[test]
    fn aec_bypass_logic() {
        let sw = MicAecMode::SoftwareAec3.as_u8();
        let hw = MicAecMode::HardwareVoiceComm.as_u8();
        let off = MicAecMode::Off.as_u8();

        assert!(should_run_software_aec(sw, false));
        assert!(!should_run_software_aec(sw, true));
        assert!(!should_run_software_aec(hw, false));
        assert!(!should_run_software_aec(hw, true));
        assert!(!should_run_software_aec(off, false));
        assert!(!should_run_software_aec(off, true));

        assert!(should_run_apm_capture(sw));
        assert!(!should_run_apm_capture(hw));
        assert!(!should_run_apm_capture(off));

        let cfg_speaker = build_sonora_config(sw, false);
        assert!(cfg_speaker.echo_canceller.is_some());
        assert!(cfg_speaker.noise_suppression.is_some());
        assert!(cfg_speaker.gain_controller2.is_some());
        assert!(cfg_speaker.high_pass_filter.is_some());

        let cfg_headset = build_sonora_config(sw, true);
        assert!(cfg_headset.echo_canceller.is_none());
        assert!(cfg_headset.noise_suppression.is_some());

        let cfg_hw = build_sonora_config(hw, false);
        assert!(cfg_hw.echo_canceller.is_none());
        assert!(cfg_hw.noise_suppression.is_none());
    }

    #[test]
    fn effective_bitrate_and_fec_rules() {
        let wifi = MicConfig {
            enabled: true,
            bitrate_kbps: 0,
            low_delay: false,
            fec: true,
            dtx: true,
            aec_mode: MicAecMode::SoftwareAec3.as_u8(),
        };
        assert_eq!(effective_bitrate_bps(&wifi), 48_000);
        assert!(effective_fec(&wifi));

        let usb = MicConfig {
            enabled: true,
            bitrate_kbps: 0,
            low_delay: true,
            fec: true, // must be ignored in low_delay USB mode
            dtx: false,
            aec_mode: MicAecMode::SoftwareAec3.as_u8(),
        };
        assert_eq!(effective_bitrate_bps(&usb), 64_000);
        assert!(!effective_fec(&usb));

        let custom = MicConfig {
            enabled: true,
            bitrate_kbps: 96,
            low_delay: true,
            fec: false,
            dtx: false,
            aec_mode: MicAecMode::Off.as_u8(),
        };
        assert_eq!(effective_bitrate_bps(&custom), 96_000);
    }

    #[test]
    fn pipeline_roundtrip_downlink_decode_and_uplink_encode() {
        let mut dsp = AudioDspPipeline::new();

        // 1. Encode a real 10 ms stereo Opus frame and decode via downlink path.
        let mut stereo_enc =
            opus::Encoder::new(SAMPLE_RATE, opus::Channels::Stereo, opus::Application::LowDelay)
                .unwrap();
        let stereo_pcm = vec![1000i16; FRAME_SAMPLES * STEREO_CHANNELS];
        let opus_pkt = stereo_enc.encode_vec(&stereo_pcm, 400).unwrap();
        let decoded = dsp.decode_downlink_and_feed_render(&opus_pkt).unwrap();
        assert_eq!(decoded.len(), FRAME_SAMPLES * STEREO_CHANNELS * 2);

        // 2. While mic disabled, push_mic_pcm emits nothing.
        let mic_frame = vec![500i16; FRAME_SAMPLES];
        assert!(dsp.push_mic_pcm(&mic_frame).is_empty());

        // 3. Enable Wi-Fi Voip mode with FEC + DTX and push 2 frames (960 samples).
        dsp.apply_mic_config(MicConfig {
            enabled: true,
            bitrate_kbps: 48,
            low_delay: false,
            fec: true,
            dtx: true,
            aec_mode: MicAecMode::SoftwareAec3.as_u8(),
        });
        dsp.apply_mic_telemetry(MicTelemetry { loss_permille: 80, jitter_ms: 12 });
        let two_frames = vec![1200i16; FRAME_SAMPLES * 2];
        let out = dsp.push_mic_pcm(&two_frames);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].seq_num, 0);
        assert_eq!(out[1].seq_num, 1);
        assert_eq!(out[0].duration_ms, 10);
        assert!(out[0].is_mono_48k());
        assert!(out[0].has_fec());

        // 4. Switch to USB LowDelay + headset route -> FEC disabled.
        dsp.set_headset_route(true);
        assert!(dsp.is_headset());
        dsp.apply_mic_config(MicConfig {
            enabled: true,
            bitrate_kbps: 64,
            low_delay: true,
            fec: true,
            dtx: false,
            aec_mode: MicAecMode::SoftwareAec3.as_u8(),
        });
        let usb_out = dsp.push_mic_pcm(&mic_frame);
        assert_eq!(usb_out.len(), 1);
        assert!(usb_out[0].is_mono_48k());
        assert!(!usb_out[0].has_fec());
    }
}
