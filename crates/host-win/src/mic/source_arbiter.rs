//! Single Active Mic Source arbiter (`--both` USB + LAN) with 10 ms failover crossfade.
//!
//! Ensures at most ONE connected client is instructed to capture and stream microphone audio
//! at any time (`Auto` prefers USB > LAN; manual `Usb`, `Lan`, and `Off` overrides supported).
//! When the active source disconnects or switches, emits a 1-frame (480 samples = 10 ms)
//! linear fade-out to `0.0` so the virtual microphone never produces audible pops or clicks.

use rv_proto::{MicAecMode, MicConfig};

use crate::mic::MIC_FRAME_SAMPLES;

/// User-selected microphone source routing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MicSourceMode {
    Off,
    #[default]
    Auto,
    Usb,
    Lan,
}

impl MicSourceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Usb => "usb",
            Self::Lan => "lan",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "usb" => Some(Self::Usb),
            "lan" => Some(Self::Lan),
            _ => None,
        }
    }
}

/// Physical transport link of a connected client eligible to supply microphone audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicSourceLink {
    Usb,
    Lan,
}

impl MicSourceLink {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Lan => "lan",
        }
    }

    pub fn from_link_str(link: &str) -> Self {
        if link == "lan" {
            Self::Lan
        } else {
            Self::Usb
        }
    }
}

/// Manages Single Active Mic Source selection and 10 ms failover crossfade state.
#[derive(Debug, Clone)]
pub struct MicSourceArbiter {
    mode: MicSourceMode,
    muted: bool,
    aec_mode: MicAecMode,
    usb_connected: bool,
    lan_connected: bool,
    active: Option<MicSourceLink>,
    /// Armed when the active source disconnects or changes: next output frame fades linearly to 0.0.
    failover_fade_pending: bool,
    /// Last output sample amplitude before failover (used to ramp cleanly to 0.0).
    last_sample: f32,
}

impl Default for MicSourceArbiter {
    fn default() -> Self {
        Self::new()
    }
}

impl MicSourceArbiter {
    pub fn new() -> Self {
        Self {
            mode: MicSourceMode::Off,
            muted: false,
            aec_mode: MicAecMode::SoftwareAec3,
            usb_connected: false,
            lan_connected: false,
            active: None,
            failover_fade_pending: false,
            last_sample: 0.0,
        }
    }

    pub fn mode(&self) -> MicSourceMode {
        self.mode
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    pub fn aec_mode(&self) -> MicAecMode {
        self.aec_mode
    }

    pub fn active_source(&self) -> Option<MicSourceLink> {
        self.active
    }

    pub fn active_source_str(&self) -> &'static str {
        match self.active {
            Some(link) => link.as_str(),
            None => "none",
        }
    }

    /// Updates user settings (`mode`, `muted`, `aec_mode`) and recomputes the active source.
    /// Returns `true` if effective routing or client config changed.
    pub fn update_settings(
        &mut self,
        mode: Option<MicSourceMode>,
        muted: Option<bool>,
        aec_mode: Option<MicAecMode>,
    ) -> bool {
        let mut changed = false;
        if let Some(m) = mode {
            if self.mode != m {
                self.mode = m;
                changed = true;
            }
        }
        if let Some(m) = muted {
            if self.muted != m {
                self.muted = m;
                if m {
                    self.failover_fade_pending = true;
                }
                changed = true;
            }
        }
        if let Some(a) = aec_mode {
            if self.aec_mode != a {
                self.aec_mode = a;
                changed = true;
            }
        }
        if self.recompute_active() {
            changed = true;
        }
        changed
    }

    /// Updates connection state for `Usb` or `Lan` client.
    /// Returns `true` if the active source changed.
    pub fn set_link_connected(&mut self, link: MicSourceLink, connected: bool) -> bool {
        match link {
            MicSourceLink::Usb => self.usb_connected = connected,
            MicSourceLink::Lan => self.lan_connected = connected,
        }
        self.recompute_active()
    }

    /// Recomputes the single active mic source (`Auto`: USB > LAN).
    fn recompute_active(&mut self) -> bool {
        let next = match self.mode {
            MicSourceMode::Off => None,
            MicSourceMode::Auto => {
                if self.usb_connected {
                    Some(MicSourceLink::Usb)
                } else if self.lan_connected {
                    Some(MicSourceLink::Lan)
                } else {
                    None
                }
            }
            MicSourceMode::Usb => self.usb_connected.then_some(MicSourceLink::Usb),
            MicSourceMode::Lan => self.lan_connected.then_some(MicSourceLink::Lan),
        };
        if next != self.active {
            if self.active.is_some() {
                self.failover_fade_pending = true;
            }
            self.active = next;
            true
        } else {
            false
        }
    }

    /// Builds the exact `MicConfig` to send to `link` (at most one link gets `enabled = true`).
    pub fn mic_config_for(&self, link: MicSourceLink) -> MicConfig {
        let enabled = self.active == Some(link) && !self.muted;
        match link {
            MicSourceLink::Usb => MicConfig {
                enabled,
                bitrate_kbps: 64,
                low_delay: true,
                fec: false,
                dtx: true,
                aec_mode: self.aec_mode.as_u8(),
            },
            MicSourceLink::Lan => MicConfig {
                enabled,
                bitrate_kbps: 48,
                low_delay: false,
                fec: true,
                dtx: true,
                aec_mode: self.aec_mode.as_u8(),
            },
        }
    }

    /// Records the final sample value of a normal output frame for clickless failover fade-out.
    pub fn note_last_sample(&mut self, sample: f32) {
        self.last_sample = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }

    /// Returns `true` if a 10 ms (480-sample) failover fade-out frame is pending.
    pub fn failover_fade_pending(&self) -> bool {
        self.failover_fade_pending
    }

    /// Generates a 1-frame (480 samples = 10 ms) linear crossfade from `last_sample` to `0.0`
    /// when a source disconnect/switch occurred. Returns `true` if a fade frame was written.
    pub fn take_failover_fade_frame(&mut self, out: &mut [f32; MIC_FRAME_SAMPLES]) -> bool {
        if !self.failover_fade_pending {
            return false;
        }
        self.failover_fade_pending = false;
        let start = self.last_sample;
        let denom = (MIC_FRAME_SAMPLES.saturating_sub(1)).max(1) as f32;
        for (i, s) in out.iter_mut().enumerate() {
            let gain = 1.0 - (i as f32 / denom);
            *s = (start * gain).clamp(-1.0, 1.0);
        }
        self.last_sample = 0.0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_prefers_usb_over_lan_and_fails_over_with_crossfade() {
        let mut arb = MicSourceArbiter::new();
        arb.update_settings(Some(MicSourceMode::Auto), Some(false), None);
        assert_eq!(arb.active_source(), None);

        // LAN connects first -> LAN becomes active.
        assert!(arb.set_link_connected(MicSourceLink::Lan, true));
        assert_eq!(arb.active_source(), Some(MicSourceLink::Lan));
        assert!(arb.mic_config_for(MicSourceLink::Lan).enabled);
        assert!(!arb.mic_config_for(MicSourceLink::Usb).enabled);

        // USB connects -> Auto switches to USB (USB > LAN), arming crossfade.
        arb.note_last_sample(0.6);
        assert!(arb.set_link_connected(MicSourceLink::Usb, true));
        assert_eq!(arb.active_source(), Some(MicSourceLink::Usb));
        assert!(arb.failover_fade_pending());

        let usb_cfg = arb.mic_config_for(MicSourceLink::Usb);
        let lan_cfg = arb.mic_config_for(MicSourceLink::Lan);
        assert!(usb_cfg.enabled && usb_cfg.low_delay && !usb_cfg.fec && usb_cfg.bitrate_kbps == 64);
        assert!(!lan_cfg.enabled && !lan_cfg.low_delay && lan_cfg.fec && lan_cfg.bitrate_kbps == 48);

        let mut fade = [0.0f32; MIC_FRAME_SAMPLES];
        assert!(arb.take_failover_fade_frame(&mut fade));
        assert!((fade[0] - 0.6).abs() < 1e-5);
        assert!(fade[MIC_FRAME_SAMPLES - 1].abs() < 1e-6);
        assert!(!arb.failover_fade_pending());

        // USB disconnects -> automatic failover back to LAN with crossfade.
        arb.note_last_sample(-0.8);
        assert!(arb.set_link_connected(MicSourceLink::Usb, false));
        assert_eq!(arb.active_source(), Some(MicSourceLink::Lan));
        assert!(arb.failover_fade_pending());
        assert!(arb.take_failover_fade_frame(&mut fade));
        assert!((fade[0] + 0.8).abs() < 1e-5);
        assert!(fade[MIC_FRAME_SAMPLES - 1].abs() < 1e-6);
    }

    #[test]
    fn manual_mode_overrides_and_mute() {
        let mut arb = MicSourceArbiter::new();
        arb.set_link_connected(MicSourceLink::Usb, true);
        arb.set_link_connected(MicSourceLink::Lan, true);

        // Manual LAN override even when USB is connected.
        arb.update_settings(Some(MicSourceMode::Lan), None, None);
        assert_eq!(arb.active_source(), Some(MicSourceLink::Lan));
        assert!(arb.mic_config_for(MicSourceLink::Lan).enabled);
        assert!(!arb.mic_config_for(MicSourceLink::Usb).enabled);

        // Manual USB override.
        arb.update_settings(Some(MicSourceMode::Usb), None, None);
        assert_eq!(arb.active_source(), Some(MicSourceLink::Usb));

        // Muted keeps active source selected but sets MicConfig.enabled = false.
        arb.update_settings(None, Some(true), None);
        assert_eq!(arb.active_source(), Some(MicSourceLink::Usb));
        assert!(!arb.mic_config_for(MicSourceLink::Usb).enabled);

        // Off disables everything.
        arb.update_settings(Some(MicSourceMode::Off), Some(false), None);
        assert_eq!(arb.active_source(), None);
        assert!(!arb.mic_config_for(MicSourceLink::Usb).enabled);
        assert!(!arb.mic_config_for(MicSourceLink::Lan).enabled);
    }
}
