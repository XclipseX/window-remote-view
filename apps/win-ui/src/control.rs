//! Protocol between the UI and `rv-host --json-status` (JSON lines).

use serde::{Deserialize, Deserializer, Serialize};

fn null_to_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Starting,
    Waiting,
    Connecting,
    Connected,
    Streaming,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    Usb,
    Lan,
    Adb,
    #[default]
    None,
}

/// Virtual Microphone status reported by the host (additive; absent on older hosts).
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(default)]
pub struct MicStatus {
    #[serde(deserialize_with = "null_to_default")]
    pub mode: String,
    #[serde(deserialize_with = "null_to_default")]
    pub active_source: String,
    #[serde(deserialize_with = "null_to_default")]
    pub muted: bool,
    #[serde(deserialize_with = "null_to_default")]
    pub aec_mode: String,
    #[serde(deserialize_with = "null_to_default")]
    pub client_state: String,
    #[serde(deserialize_with = "null_to_default")]
    pub input_kind: String,
    #[serde(deserialize_with = "null_to_default")]
    pub message: String,
    #[serde(deserialize_with = "null_to_default")]
    pub vu_level: f32,
    #[serde(deserialize_with = "null_to_default")]
    pub jitter_ms: u16,
    #[serde(deserialize_with = "null_to_default")]
    pub loss_permille: u16,
    #[serde(deserialize_with = "null_to_default")]
    pub vbcable_installed: bool,
    #[serde(deserialize_with = "null_to_default")]
    pub vbcable_max_latency_samples: u32,
    #[serde(deserialize_with = "null_to_default")]
    pub vbcable_latency_warning: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct StatusEvent {
    /// Wi-Fi/LAN health reported by the host (additive; absent on older hosts).
    #[serde(flatten, default)]
    pub lan: LanInfo,
    pub state: State,
    #[serde(default)]
    pub link: Link,
    #[serde(default)]
    pub peer: Option<String>,
    #[serde(default)]
    pub otp: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    /// Virtual Microphone telemetry/state reported by the host (additive; absent on older hosts).
    #[serde(default)]
    pub mic: Option<MicStatus>,
}

/// Wi-Fi/LAN info added to `status` events (all optional for backward compatibility).
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
pub struct LanInfo {
    /// Bind / receiver error of the UDP 47800 socket, shown in red.
    #[serde(default)]
    pub lan_error: Option<String>,
    /// IPv4 addresses the beacon is sent on (`ip (adapter)`).
    #[serde(default)]
    pub lan_ips: Vec<String>,
    /// `open` (PIN-less) or `pin`.
    #[serde(default)]
    pub lan_pairing: Option<String>,
    /// Git sha of the running host worker (compare with the GUI to spot version skew).
    #[serde(default)]
    pub build: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
pub struct StatsEvent {
    #[serde(default)]
    pub fps: f32,
    #[serde(default)]
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub encode_ms: f32,
    #[serde(default)]
    pub rtt_ms: Option<f32>,
    #[serde(default)]
    pub decode_ms: Option<f64>,
    #[serde(default)]
    pub encoder: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Frame-time metrics of frames actually sent (absent = 0 on older hosts).
    #[serde(default)]
    pub fps_now: f32,
    #[serde(default)]
    pub fps_avg: f32,
    #[serde(default)]
    pub fps_low1: f32,
    #[serde(default)]
    pub frame_ms_mean: f32,
    #[serde(default)]
    pub frame_ms_std: f32,
    #[serde(default)]
    pub frame_ms_var: f32,
    /// Optional Virtual Microphone telemetry piggybacked on live stats ticks.
    #[serde(default)]
    pub mic: Option<MicStatus>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DeviceItem {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub serial: String,
    #[serde(default)]
    pub vid: u16,
    #[serde(default)]
    pub pid: u16,
    /// Already in Android Open Accessory mode (18D1:2D00/2D01).
    #[serde(default)]
    pub accessory: bool,
    /// libusb can open it; false on Windows means the WinUSB driver is missing.
    #[serde(default = "yes")]
    pub driver_ok: bool,
    #[serde(default)]
    pub connected: bool,
}

fn yes() -> bool {
    true
}

impl From<rv_host_win::control::DeviceItem> for DeviceItem {
    fn from(d: rv_host_win::control::DeviceItem) -> Self {
        Self {
            kind: d.kind,
            name: d.name,
            serial: d.serial,
            vid: d.vid,
            pid: d.pid,
            accessory: d.accessory,
            driver_ok: d.driver_ok,
            connected: d.connected,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

/// `{"event":"bench",...}`: benchmark progress / result from the worker (additive; see `bench.rs`).
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
pub struct BenchEvent {
    /// `started`, `phase`, `finalizing`, `done`, `cancelled` or `error`.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub id: Option<String>,
    /// Desktop rectangle being captured `[left, top, right, bottom]` (virtual-desktop pixels).
    #[serde(default)]
    pub rect: Option<[i32; 4]>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub md_path: Option<String>,
    #[serde(default)]
    pub json_path: Option<String>,
    /// Whole report on `done`.
    #[serde(default)]
    pub report: Option<serde_json::Value>,
}

/// Events emitted by the host on stdout.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum HostEvent {
    Status(StatusEvent),
    Stats(StatsEvent),
    Devices { items: Vec<DeviceItem> },
    Log { level: LogLevel, msg: String },
    Bench(BenchEvent),
    Mic(MicStatus),
}

/// Commands sent to the host on stdin.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HostCmd {
    SetQuality { quality: u8 },
    SetFps { fps: u32 },
    SetIdleFps { fps: u32 },
    SetAudio { muted: bool, volume: u32 },
    SetMic { mode: String, muted: bool, aec: String },
    SetResolution { width: u32, height: u32 },
    RequestIdr,
    RequestLog,
    NewOtp,
    /// Drop the stale virtual-display size; recreate the monitor at the next client Hello.
    ResetDisplay,
    /// Retry the USB link now for this device card.
    Connect { serial: String },
    /// Benchmark control: `action` = `start`, `phase`, `stop` or `cancel`.
    Bench {
        action: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        variant: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        amf_input: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        game_priority: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        amf_pipeline: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        amf_depth: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        gpu_sync: Option<bool>,
        /// `Some(0)` = intra refresh off for the phase, `Some(n)` = full cycle of `n` frames.
        #[serde(skip_serializing_if = "Option::is_none")]
        intra_refresh_frames: Option<u32>,
        /// `Some(false)` = A/B with legacy polling on the video thread instead of the dedicated AMF drain thread.
        #[serde(skip_serializing_if = "Option::is_none")]
        amf_drain: Option<bool>,
    },
    Stop,
}

impl HostCmd {
    pub fn set_mic(mode: &str, muted: bool, aec: &str) -> Self {
        HostCmd::SetMic {
            mode: mode.to_string(),
            muted,
            aec: aec.to_string(),
        }
    }

    pub fn bench(action: &'static str) -> Self {
        HostCmd::Bench { action, name: None, variant: None, amf_input: None, game_priority: None, amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh_frames: None, amf_drain: None }
    }
}

impl HostCmd {
    pub fn to_line(&self) -> String {
        let mut s = serde_json::to_string(self).unwrap_or_default();
        s.push('\n');
        s
    }
}

pub fn parse_event(line: &str) -> Option<HostEvent> {
    serde_json::from_str(line.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_status() {
        let l = r#"{"event":"status","state":"waiting","link":"usb","peer":null,"otp":"123456","message":"Chờ"}"#;
        match parse_event(l) {
            Some(HostEvent::Status(s)) => {
                assert_eq!(s.state, State::Waiting);
                assert_eq!(s.link, Link::Usb);
                assert_eq!(s.peer, None);
                assert_eq!(s.otp.as_deref(), Some("123456"));
                assert_eq!(s.mic, None);
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn parse_status_with_mic() {
        let l = r#"{"event":"status","state":"streaming","link":"usb","peer":"Tab S10+","mic":{"mode":"auto","active_source":"usb","muted":false,"aec_mode":"software","client_state":"active","input_kind":"speaker_phone","message":"","vu_level":0.42,"jitter_ms":8,"loss_permille":5,"vbcable_installed":true,"vbcable_max_latency_samples":7168,"vbcable_latency_warning":true}}"#;
        match parse_event(l) {
            Some(HostEvent::Status(s)) => {
                let m = s.mic.expect("mic status present");
                assert_eq!(m.mode, "auto");
                assert_eq!(m.active_source, "usb");
                assert!(!m.muted);
                assert_eq!(m.aec_mode, "software");
                assert_eq!(m.client_state, "active");
                assert_eq!(m.input_kind, "speaker_phone");
                assert!((m.vu_level - 0.42).abs() < 1e-5);
                assert_eq!(m.jitter_ms, 8);
                assert_eq!(m.loss_permille, 5);
                assert!(m.vbcable_installed);
                assert_eq!(m.vbcable_max_latency_samples, 7168);
                assert!(m.vbcable_latency_warning);
            }
            o => panic!("{o:?}"),
        }
        // Partial / null fields inside mic still parse cleanly.
        let partial = r#"{"event":"status","state":"waiting","mic":{"mode":"off","active_source":null,"message":null}}"#;
        match parse_event(partial) {
            Some(HostEvent::Status(s)) => {
                let m = s.mic.expect("partial mic status");
                assert_eq!(m.mode, "off");
                assert_eq!(m.active_source, "");
                assert_eq!(m.message, "");
                assert!(!m.vbcable_installed);
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn parse_stats() {
        let l = r#"{"event":"stats","fps":59.8,"bitrate_kbps":25000,"encode_ms":3.2,"rtt_ms":null,"encoder":"NVENC","width":2560,"height":1600}"#;
        match parse_event(l) {
            Some(HostEvent::Stats(s)) => {
                assert_eq!(s.bitrate_kbps, 25000);
                assert_eq!(s.rtt_ms, None);
                assert_eq!(s.decode_ms, None);
                assert_eq!(s.width, 2560);
                // Older hosts do not send the frame-time fields.
                assert_eq!(s.fps_low1, 0.0);
                assert_eq!(s.frame_ms_var, 0.0);
            }
            o => panic!("{o:?}"),
        }
        let l = r#"{"event":"stats","fps":60.0,"decode_ms":2.75,"fps_now":59.0,"fps_avg":58.5,"fps_low1":41.2,"frame_ms_mean":17.1,"frame_ms_std":3.4,"frame_ms_var":11.6}"#;
        match parse_event(l) {
            Some(HostEvent::Stats(s)) => {
                assert_eq!(s.decode_ms, Some(2.75));
                assert_eq!(s.fps_now, 59.0);
                assert_eq!(s.fps_avg, 58.5);
                assert_eq!(s.fps_low1, 41.2);
                assert_eq!(s.frame_ms_mean, 17.1);
                assert_eq!(s.frame_ms_std, 3.4);
                assert_eq!(s.frame_ms_var, 11.6);
            }
            o => panic!("{o:?}"),
        }
        let l = r#"{"event":"stats","fps":60.0,"decode_ms":null}"#;
        match parse_event(l) {
            Some(HostEvent::Stats(s)) => assert_eq!(s.decode_ms, None),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn parse_devices_and_log() {
        let l = r#"{"event":"devices","items":[{"kind":"usb","name":"SM-X920","serial":"R1"}]}"#;
        assert!(matches!(parse_event(l), Some(HostEvent::Devices { items }) if items.len() == 1 && items[0].driver_ok));
        let l = r#"{"event":"devices","items":[{"kind":"usb","name":"Galaxy Tab S10+ (SM-X826B)","serial":"1-5","vid":6353,"pid":11520,"accessory":true,"driver_ok":false,"connected":false}]}"#;
        match parse_event(l) {
            Some(HostEvent::Devices { items }) => {
                assert!(items[0].accessory && !items[0].driver_ok);
                assert_eq!(items[0].pid, 0x2d00);
            }
            o => panic!("{o:?}"),
        }
        let l = r#"{"event":"log","level":"warn","msg":"x"}"#;
        assert!(matches!(parse_event(l), Some(HostEvent::Log { level: LogLevel::Warn, .. })));
        assert!(parse_event("garbage").is_none());
        assert!(parse_event(r#"{"event":"future"}"#).is_none());
    }

    #[test]
    fn bench_event_and_cmd() {
        let l = r#"{"event":"bench","state":"started","id":"20261206-101500","rect":[0,0,2800,1752]}"#;
        match parse_event(l) {
            Some(HostEvent::Bench(b)) => {
                assert_eq!(b.state, "started");
                assert_eq!(b.rect, Some([0, 0, 2800, 1752]));
                assert!(b.report.is_none());
            }
            o => panic!("{o:?}"),
        }
        let l = r#"{"event":"bench","state":"done","md_path":"C:/x.md","report":{"phases":[]}}"#;
        assert!(matches!(parse_event(l), Some(HostEvent::Bench(b)) if b.report.is_some() && b.md_path.is_some()));
        assert_eq!(HostCmd::bench("start").to_line(), "{\"cmd\":\"bench\",\"action\":\"start\"}\n");
        assert_eq!(
            HostCmd::Bench { action: "phase", name: Some("scroll".into()), variant: Some("B".into()), amf_input: Some("bgra"), game_priority: Some(false), amf_pipeline: None, amf_depth: None, gpu_sync: None, intra_refresh_frames: None, amf_drain: None }.to_line(),
            "{\"cmd\":\"bench\",\"action\":\"phase\",\"name\":\"scroll\",\"variant\":\"B\",\"amf_input\":\"bgra\",\"game_priority\":false}\n"
        );
    }

    #[test]
    fn cmd_lines() {
        assert_eq!(HostCmd::SetQuality { quality: 80 }.to_line(), "{\"cmd\":\"set_quality\",\"quality\":80}\n");
        assert_eq!(
            HostCmd::set_mic("auto", false, "software").to_line(),
            "{\"cmd\":\"set_mic\",\"mode\":\"auto\",\"muted\":false,\"aec\":\"software\"}\n"
        );
        assert_eq!(HostCmd::RequestIdr.to_line(), "{\"cmd\":\"request_idr\"}\n");
        assert_eq!(HostCmd::RequestLog.to_line(), "{\"cmd\":\"request_log\"}\n");
        assert_eq!(HostCmd::NewOtp.to_line(), "{\"cmd\":\"new_otp\"}\n");
        assert_eq!(HostCmd::Connect { serial: "1-5".into() }.to_line(), "{\"cmd\":\"connect\",\"serial\":\"1-5\"}\n");
        assert_eq!(
            HostCmd::SetResolution { width: 1920, height: 1080 }.to_line(),
            "{\"cmd\":\"set_resolution\",\"width\":1920,\"height\":1080}\n"
        );
        assert_eq!(
            HostCmd::SetResolution { width: 0, height: 0 }.to_line(),
            "{\"cmd\":\"set_resolution\",\"width\":0,\"height\":0}\n"
        );
    }
}
