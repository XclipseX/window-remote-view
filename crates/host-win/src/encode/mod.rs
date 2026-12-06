//! Video encoders.
//!
//! Selection order (see [`create_encoder`]):
//! 1. Native AMD AMF DX11 (`amf.rs`): HEVC -> H.264
//! 2. Media Foundation hardware MFT D3D11 (`mf.rs`): HEVC -> H.264
//! 3. Media Foundation hardware MFT system-memory (`mf.rs`): HEVC -> H.264
//! 4. Multi-slice OpenH264 software (`openh264_mt.rs`)

use crate::capture::CapturedFrame;
use crate::{HostError, Result};

pub mod amf;
pub mod amf_ffi;
#[cfg(windows)]
pub mod mf;
pub mod openh264_mt;

#[cfg(windows)]
pub use amf::AmfEncoder;

/// Which concrete encoder is producing the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    AmfHevc,
    AmfH264,
    MfHevcHw,
    MfH264Hw,
    OpenH264,
}

impl EncoderKind {
    /// Stable name used in the JSON `stats.encoder` field.
    pub fn name(self) -> &'static str {
        match self {
            EncoderKind::AmfHevc => "amf-hevc-hw",
            EncoderKind::AmfH264 => "amf-h264-hw",
            EncoderKind::MfHevcHw => "mf-hevc-hw",
            EncoderKind::MfH264Hw => "mf-h264-hw",
            EncoderKind::OpenH264 => "openh264",
        }
    }
    pub fn codec_flag(self) -> u8 {
        match self {
            EncoderKind::AmfHevc | EncoderKind::MfHevcHw => rv_proto::codec_flags::CODEC_H265,
            _ => rv_proto::codec_flags::CODEC_H264,
        }
    }
    pub fn slider_codec(self) -> rv_session::Codec {
        match self {
            EncoderKind::AmfHevc | EncoderKind::MfHevcHw => rv_session::Codec::Hevc,
            _ => rv_session::Codec::H264,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecPref {
    Auto,
    Hevc,
    H264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPref {
    Auto,
    Hw,
    Sw,
}

/// Output stream parameters. `width`/`height` are the *encoded* size (even);
/// frames of another size are scaled (GPU video processor / CPU nearest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    /// `true` for USB-only reliable links (Peak-Constrained VBR); `false` when Wi-Fi/LAN is active
    /// (Latency-Constrained VBR).
    pub reliable_link: bool,
}

/// One finished access unit from a (possibly pipelined) encoder.
#[derive(Debug)]
pub struct EncodedUnit {
    pub data: Vec<u8>,
    /// The unit starts a new coded video sequence (IDR / forced key frame).
    pub key: bool,
    /// When the source frame was handed to the encoder.
    pub submitted: std::time::Instant,
    /// When the encoder delivered this output.
    pub done: std::time::Instant,
}

/// Callback invoked directly from an async encoder drain thread the instant a frame finishes.
pub type OutputCallback = std::sync::Arc<dyn Fn(EncodedUnit) + Send + Sync>;

pub trait VideoEncoder {
    /// Encode one frame to an Annex-B bitstream. May return an empty Vec if
    /// the encoder chose to skip the frame.
    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<u8>>;
    /// Pipelining-aware variant of [`VideoEncoder::encode`]: submits `frame` and returns every output
    /// that is ready (which may belong to earlier frames, or be empty while the frame is still in
    /// flight). The default is the synchronous `encode`.
    fn encode_units(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<EncodedUnit>> {
        let submitted = std::time::Instant::now();
        let data = self.encode(frame, force_idr)?;
        Ok(if data.is_empty() {
            Vec::new()
        } else {
            vec![EncodedUnit { data, key: force_idr, submitted, done: std::time::Instant::now() }]
        })
    }
    /// Collects finished outputs of frames still in flight, waiting at most about `max_wait`.
    fn poll_units(&mut self, _max_wait: std::time::Duration) -> Result<Vec<EncodedUnit>> {
        Ok(Vec::new())
    }
    /// Frames submitted whose output has not been delivered yet (always 0 for synchronous encoders).
    fn in_flight(&self) -> usize {
        0
    }
    /// True when a dedicated background thread drains encoder outputs asynchronously, so
    /// `poll_units(Duration::ZERO)` is a non-blocking channel pop and never delays `SubmitInput`.
    fn has_async_drain(&self) -> bool {
        false
    }
    /// Registers a direct output callback invoked from the background drain thread immediately on
    /// VCN completion (eliminates pickup latency while the video thread sleeps in capture).
    /// Returns `true` if direct push is active.
    fn set_output_callback(&mut self, _cb: Option<OutputCallback>) -> bool {
        false
    }
    /// `rv_proto::codec_flags::CODEC_*` of the produced stream.
    fn codec(&self) -> u8;
    /// Which encoder this is.
    fn kind(&self) -> EncoderKind;
    /// Change the target bitrate without re-initialising. `Ok(true)` if
    /// applied live, `Ok(false)` if the caller must rebuild the encoder.
    fn set_bitrate(&mut self, _bps: u32) -> Result<bool> {
        Ok(false)
    }
    /// True if the encoder is fed from D3D11 textures (MF hardware path with a
    /// D3D manager). A failing D3D encoder is retried once in system-memory mode.
    fn uses_d3d(&self) -> bool {
        false
    }
    /// Tells the rate controller the frame rate content is really delivered at (so bits-per-frame
    /// are allocated for it). `Ok(false)` = unsupported / not applied. Never re-initialises.
    fn set_rate_control_fps(&mut self, _fps: u32) -> Result<bool> {
        Ok(false)
    }
    /// `Some((w, h))` when this encoder wants frames already converted to NV12 (BT.709 limited) at
    /// that encode size by the capture, straight from the duplication surface (no BGRA copy).
    fn nv12_capture_size(&self) -> Option<(u32, u32)> {
        None
    }
    /// True (once, then cleared) when the last `encode_units` call did NOT take the frame (encoder input full /
    /// stalled): the caller must keep the frame "dirty" and submit it again, or a screen that stops changing
    /// right after that frame would keep showing the stale region until the next change.
    fn take_skipped(&mut self) -> bool {
        false
    }
    /// Full gradual-intra-refresh cycle in frames when the encoder runs one (every region is re-coded as
    /// intra within that many frames: stale / corrupted blocks heal by themselves). `None` = no such mechanism.
    fn intra_refresh_cycle(&self) -> Option<u32> {
        None
    }
}

/// Key-frame test from the bitstream itself (Annex-B access unit): looks at the first VCL NAL.
/// HEVC: IRAP types 16..=23 (BLA / IDR / CRA); H.264: IDR (type 5). `None` when no slice NAL is found.
pub fn annexb_is_key(hevc: bool, data: &[u8]) -> Option<bool> {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let b = data[i + 3];
            if hevc {
                let t = (b >> 1) & 0x3f;
                if t < 32 {
                    return Some((16..=23).contains(&t));
                }
            } else {
                let t = b & 0x1f;
                if (1..=5).contains(&t) {
                    return Some(t == 5);
                }
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    None
}

/// Software path limits (keeps CPU sane): at most 1920x1080 and 60 fps.
pub const SW_MAX_W: u32 = 1920;
pub const SW_MAX_H: u32 = 1080;
pub const SW_MAX_FPS: u32 = 60;

/// Caps an encode size/fps for the OpenH264 software path, keeping the aspect
/// ratio and even dimensions.
pub fn cap_software(w: u32, h: u32, fps: u32) -> (u32, u32, u32) {
    let fps = fps.min(SW_MAX_FPS);
    if w <= SW_MAX_W && h <= SW_MAX_H {
        return (w & !1, h & !1, fps);
    }
    let sx = SW_MAX_W as f64 / w as f64;
    let sy = SW_MAX_H as f64 / h as f64;
    let s = sx.min(sy);
    let nw = ((w as f64 * s) as u32 & !1).max(2);
    let nh = ((h as f64 * s) as u32 & !1).max(2);
    (nw, nh, fps)
}

/// Watches a hardware encoder and decides when it must be abandoned: it did
/// not emit any output within 1 s of the first input, or it errored before it
/// ever produced output. Once it has produced output it is given more slack.
#[derive(Debug, Default)]
pub struct HwSupervisor {
    produced: bool,
    fail_streak: u32,
}

/// How long a hardware encoder may stay silent after its first input.
pub const HW_FIRST_OUTPUT: std::time::Duration = std::time::Duration::from_secs(1);

impl HwSupervisor {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn on_output(&mut self) {
        self.produced = true;
        self.fail_streak = 0;
    }
    /// `since_first_input`: time since the first frame was fed to this encoder.
    /// `Some(reason)` = give up on the hardware encoder.
    pub fn on_empty(&mut self, since_first_input: std::time::Duration) -> Option<&'static str> {
        if !self.produced && since_first_input > HW_FIRST_OUTPUT {
            Some("no output within 1 s of the first input")
        } else {
            None
        }
    }
    /// An encode error. `Some(reason)` = give up.
    pub fn on_error(&mut self) -> Option<&'static str> {
        self.fail_streak += 1;
        if !self.produced {
            Some("error before any output")
        } else if self.fail_streak >= 3 {
            Some("3 consecutive errors")
        } else {
            None
        }
    }
}

/// MF kinds that must be built without the D3D11 device manager (system-memory
/// NV12 input). Per kind, so a D3D failure of one codec does not take the other
/// codec's (possibly working) D3D path away.
static NO_D3D: std::sync::Mutex<Vec<EncoderKind>> = std::sync::Mutex::new(Vec::new());

pub fn set_no_d3d(kind: EncoderKind, v: bool) {
    if let Ok(mut b) = NO_D3D.lock() {
        b.retain(|k| *k != kind);
        if v {
            b.push(kind);
        }
    }
}

pub fn no_d3d(kind: EncoderKind) -> bool {
    NO_D3D.lock().map(|b| b.contains(&kind)).unwrap_or(false)
}

/// What to do after a hardware encoder was declared broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwFailAction {
    /// This kind is rebuilt in system-memory mode (after the other kind's D3D path was tried).
    RetryWithoutD3d,
    /// This kind is blocked; another hardware kind is still available.
    NextEncoder,
    /// Stop using hardware encoders (OpenH264 for the rest of the process).
    UseSoftware,
}

/// True when no hardware encoder kind usable for this client is left.
pub fn hw_exhausted(hevc_ok: bool) -> bool {
    let h264_done = is_blocked(EncoderKind::AmfH264) && is_blocked(EncoderKind::MfH264Hw);
    let hevc_done = !hevc_ok || (is_blocked(EncoderKind::AmfHevc) && is_blocked(EncoderKind::MfHevcHw));
    h264_done && hevc_done
}

/// Applies the per-encoder policy. The resulting order (see `create_encoder`) is
/// AMF HEVC -> AMF H.264 -> MF HEVC D3D -> MF H.264 D3D -> MF HEVC sysmem -> MF H.264 sysmem -> OpenH264.
/// `hevc_ok` is false when the client cannot decode HEVC (HEVC is then never a candidate).
pub fn on_hw_failure(kind: EncoderKind, uses_d3d: bool, hevc_ok: bool) -> HwFailAction {
    if uses_d3d && !no_d3d(kind) {
        set_no_d3d(kind, true);
        return HwFailAction::RetryWithoutD3d;
    }
    block_encoder(kind);
    if hw_exhausted(hevc_ok) {
        HwFailAction::UseSoftware
    } else {
        HwFailAction::NextEncoder
    }
}

/// Builds the best available encoder. `sample` is a real captured frame (its
/// D3D11 device is reused by the AMF and MF paths). `bitrate_for` maps the chosen
/// codec to a bitrate (slider formula depends on the codec). `log` receives
/// human-readable progress/warnings.
/// Encoders that failed at runtime in this process (e.g. MFT that errors on every frame).
/// `create_encoder` skips them so a broken hardware path falls back instead of looping.
static BLOCKED: std::sync::Mutex<Vec<EncoderKind>> = std::sync::Mutex::new(Vec::new());

pub fn block_encoder(kind: EncoderKind) {
    if let Ok(mut b) = BLOCKED.lock() {
        if !b.contains(&kind) {
            b.push(kind);
        }
    }
}

pub fn is_blocked(kind: EncoderKind) -> bool {
    BLOCKED.lock().map(|b| b.contains(&kind)).unwrap_or(false)
}

pub fn create_encoder(
    #[cfg_attr(not(windows), allow(unused_variables))] codec: CodecPref,
    enc: EncoderPref,
    mut cfg: EncoderConfig,
    sample: &CapturedFrame,
    bitrate_for: &dyn Fn(rv_session::Codec) -> u32,
    log: &mut dyn FnMut(&str),
) -> Result<Box<dyn VideoEncoder>> {
    cfg.width &= !1;
    cfg.height &= !1;
    if enc != EncoderPref::Sw {
        #[cfg(windows)]
        {
            // Pass 0: Native AMD AMF zero-copy DX11 (HEVC -> H.264).
            let mut amf_kinds = Vec::new();
            if codec != CodecPref::H264 {
                amf_kinds.push((EncoderKind::AmfHevc, amf::AmfCodec::Hevc));
            }
            amf_kinds.push((EncoderKind::AmfH264, amf::AmfCodec::H264));
            for (k, amf_codec) in amf_kinds {
                if is_blocked(k) {
                    log(&format!("encoder {} skipped (failed earlier)", k.name()));
                    continue;
                }
                let c = EncoderConfig { bitrate_bps: bitrate_for(k.slider_codec()), ..cfg };
                match amf::AmfEncoder::new(amf_codec, c, sample) {
                    Ok(e) => {
                        log(&format!("encoder: {} ({})", k.name(), e.describe()));
                        return Ok(Box::new(e));
                    }
                    Err(e) => {
                        log(&format!("encoder {} unavailable: {e}", k.name()));
                        // Block on non-AMD GPUs (amfrt64.dll absent) or genuine DX11 init failure
                        // so we do not retry AMF on every rebuild and `hw_exhausted` stays accurate.
                        // (A failure with a pre-converted NV12 sample is not proof the kind is broken:
                        // the caller retries with a BGRA frame.)
                        if (sample.texture().is_some() && sample.nv12_size().is_none())
                            || amf_ffi::AmfLibrary::global().is_err()
                        {
                            block_encoder(k);
                        }
                    }
                }
            }

            if sample.nv12_size().is_some() {
                // MF takes BGRA frames: let the caller re-capture one.
                return Err(HostError::Encoder("AMF unavailable for the pre-converted NV12 sample; a BGRA frame is needed".into()));
            }
            let mut kinds = Vec::new();
            if codec != CodecPref::H264 {
                kinds.push(EncoderKind::MfHevcHw);
            }
            kinds.push(EncoderKind::MfH264Hw);
            // Pass 1: every MF kind with its D3D path; pass 2: kinds demoted to system memory.
            for sysmem_pass in [false, true] {
                for &k in &kinds {
                    if no_d3d(k) != sysmem_pass {
                        continue;
                    }
                    if is_blocked(k) {
                        if !sysmem_pass {
                            log(&format!("encoder {} skipped (failed earlier)", k.name()));
                        }
                        continue;
                    }
                    let c = EncoderConfig { bitrate_bps: bitrate_for(k.slider_codec()), ..cfg };
                    match mf::MfEncoder::new(k, c, sample, !sysmem_pass) {
                        Ok(e) => {
                            log(&format!("encoder: {} ({})", k.name(), e.describe()));
                            return Ok(Box::new(e));
                        }
                        Err(e) => {
                            log(&format!("encoder {} unavailable: {e}", k.name()));
                            if !sysmem_pass && sample.texture().is_some() {
                                // D3D init failed: try this kind again in system-memory mode after the others.
                                set_no_d3d(k, true);
                            }
                        }
                    }
                }
            }
        }
        if enc == EncoderPref::Hw {
            return Err(HostError::Encoder("no hardware encoder available (--encoder hw)".into()));
        }
    }
    if sample.nv12_size().is_some() {
        // The capture pre-converted this frame to NV12 for AMF; MF / OpenH264 need BGRA.
        return Err(HostError::Encoder("sample frame is pre-converted NV12; a BGRA frame is needed".into()));
    }
    let _ = sample;
    log("encoder: openh264 (software)");
    Ok(Box::new(OpenH264Encoder::with_config(OpenH264Encoder::cfg_from(
        EncoderConfig { bitrate_bps: bitrate_for(rv_session::Codec::H264), ..cfg },
    ))))
}

/// BGRA8 -> NV12 (BT.709 limited), `w`/`h` even. `out` is resized to w*h*3/2.
pub fn bgra_to_nv12(bgra: &[u8], w: usize, h: usize, out: &mut Vec<u8>) {
    debug_assert!(w.is_multiple_of(2) && h.is_multiple_of(2));
    debug_assert_eq!(bgra.len(), w * h * 4);
    out.resize(w * h * 3 / 2, 0);
    let (yp, uv) = out.split_at_mut(w * h);
    for row in 0..h {
        for col in 0..w {
            let p = (row * w + col) * 4;
            let (b, g, r) = (bgra[p] as i32, bgra[p + 1] as i32, bgra[p + 2] as i32);
            yp[row * w + col] = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)).clamp(0, 255) as u8;
        }
    }
    for row in 0..h / 2 {
        for col in 0..w / 2 {
            let (mut sb, mut sg, mut sr) = (0i32, 0i32, 0i32);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = ((row * 2 + dy) * w + col * 2 + dx) * 4;
                sb += bgra[p] as i32;
                sg += bgra[p + 1] as i32;
                sr += bgra[p + 2] as i32;
            }
            let (b, g, r) = (sb / 4, sg / 4, sr / 4);
            uv[row * w + col * 2] = (128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8)).clamp(0, 255) as u8;
            uv[row * w + col * 2 + 1] = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)).clamp(0, 255) as u8;
        }
    }
}

/// Nearest-neighbour BGRA scale (CPU fallback only).
pub fn scale_bgra_nearest(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, out: &mut Vec<u8>) {
    out.resize(dw * dh * 4, 0);
    for y in 0..dh {
        let sy = y * sh / dh;
        for x in 0..dw {
            let sx = x * sw / dw;
            let (s, d) = ((sy * sw + sx) * 4, (y * dw + x) * 4);
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

/// True if an Annex-B buffer contains an SPS (H.264 type 7 / HEVC type 33).
pub fn has_sps(annexb: &[u8], hevc: bool) -> bool {
    let mut i = 0;
    while i + 3 < annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            let b = annexb[i + 3];
            let t = if hevc { (b >> 1) & 0x3f } else { b & 0x1f };
            if (hevc && t == 33) || (!hevc && t == 7) {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// BGRA8 -> planar I420 (BT.709 limited range), `w`/`h` must be even.
/// OpenH264 consumes I420 (not NV12), hence planar output.
pub fn bgra_to_i420(bgra: &[u8], w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    debug_assert!(w.is_multiple_of(2) && h.is_multiple_of(2));
    debug_assert_eq!(bgra.len(), w * h * 4);
    // Split into bands of whole chroma rows; each band is independent (same results as serial).
    let threads = if w * h >= 640 * 360 { std::thread::available_parallelism().map_or(1, |n| n.get()).min(4) } else { 1 };
    let cw = w / 2;
    let chroma_rows = h / 2;
    if threads <= 1 || chroma_rows < threads {
        i420_band(bgra, w, h, y, u, v);
        return;
    }
    let per = chroma_rows.div_ceil(threads);
    std::thread::scope(|sc| {
        let (mut by, mut bu, mut bv, mut bb) = (y, u, v, bgra);
        let mut left = chroma_rows;
        while left > 0 {
            let rows = per.min(left);
            left -= rows;
            let (y1, yr) = by.split_at_mut(rows * 2 * w);
            let (u1, ur) = bu.split_at_mut(rows * cw);
            let (v1, vr) = bv.split_at_mut(rows * cw);
            let (b1, br) = bb.split_at(rows * 2 * w * 4);
            (by, bu, bv, bb) = (yr, ur, vr, br);
            if left == 0 {
                i420_band(b1, w, rows * 2, y1, u1, v1);
            } else {
                sc.spawn(move || i420_band(b1, w, rows * 2, y1, u1, v1));
            }
        }
    });
}

/// Serial BGRA -> I420 (BT.709 limited) for `h` (even) rows.
fn i420_band(bgra: &[u8], w: usize, h: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let cw = w / 2;
    for row in 0..h {
        for col in 0..w {
            let p = (row * w + col) * 4;
            let (b, g, r) = (bgra[p] as i32, bgra[p + 1] as i32, bgra[p + 2] as i32);
            // BT.709 limited: Y = 16 + (0.1826R + 0.6142G + 0.0620B)
            let yy = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
            y[row * w + col] = yy.clamp(0, 255) as u8;
        }
    }
    for row in 0..h / 2 {
        for col in 0..cw {
            let (mut sb, mut sg, mut sr) = (0i32, 0i32, 0i32);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = ((row * 2 + dy) * w + col * 2 + dx) * 4;
                sb += bgra[p] as i32;
                sg += bgra[p + 1] as i32;
                sr += bgra[p + 2] as i32;
            }
            let (b, g, r) = (sb / 4, sg / 4, sr / 4);
            // Cb = 128 + (-0.1006R - 0.3386G + 0.4392B), Cr = 128 + (0.4392R - 0.3989G - 0.0403B)
            let cb = 128 + ((-26 * r - 87 * g + 112 * b + 128) >> 8);
            let cr = 128 + ((112 * r - 102 * g - 10 * b + 128) >> 8);
            u[row * cw + col] = cb.clamp(0, 255) as u8;
            v[row * cw + col] = cr.clamp(0, 255) as u8;
        }
    }
}

struct I420 {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

/// Software H.264 fallback (multi-slice Cisco OpenH264 via `openh264_mt`).
///
/// Works without any GPU so the pipeline runs end to end, using OpenH264's
/// multi-slice thread pool (`SM_FIXEDSLCNUM_SLICE`) and live bitrate updates.
pub struct OpenH264Encoder {
    enc: Option<openh264_mt::MtOpenH264>,
    dims: (usize, usize),
    /// Fixed output size (0,0 = follow the frame size, cropped to even).
    target: (usize, usize),
    fps: f32,
    bitrate_bps: u32,
    start: std::time::Instant,
    last_ts_ms: i64,
    frame_count: u64,
    bgra: Vec<u8>,
    scaled: Vec<u8>,
    yuv: I420,
    /// Rolling load window: (window start, frames, total encode time).
    load: (std::time::Instant, u32, std::time::Duration),
    /// Already stepped down to `SW_FALLBACK_W x SW_FALLBACK_H` (never steps back up).
    downscaled: bool,
}

/// Software encode steps down to this box (aspect kept) when it cannot keep up.
pub const SW_FALLBACK_W: u32 = 1280;
pub const SW_FALLBACK_H: u32 = 800;
/// How long the average encode time must exceed the frame budget before stepping down.
pub const SW_LOAD_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

/// Largest even size fitting `SW_FALLBACK_W x SW_FALLBACK_H` with the aspect ratio of `w x h`
/// (never larger than the input).
pub fn sw_fallback_size(w: u32, h: u32) -> (u32, u32) {
    if w == 0 || h == 0 || (w <= SW_FALLBACK_W && h <= SW_FALLBACK_H) {
        return (w & !1, h & !1);
    }
    let k = (SW_FALLBACK_W as f64 / w as f64).min(SW_FALLBACK_H as f64 / h as f64);
    ((((w as f64 * k) as u32) & !1).max(2), (((h as f64 * k) as u32) & !1).max(2))
}

/// True when the average encode time over a full window exceeds the frame budget.
pub fn sw_overloaded(frames: u32, total: std::time::Duration, fps: f32) -> bool {
    frames > 0 && fps > 0.0 && total.as_secs_f64() * 1000.0 / frames as f64 > 1000.0 / fps as f64
}

impl OpenH264Encoder {
    pub fn new(fps: u32, bitrate_bps: u32) -> Self {
        Self::with_config(EncoderConfig { width: 0, height: 0, fps, bitrate_bps, reliable_link: true })
    }

    pub(crate) fn cfg_from(c: EncoderConfig) -> EncoderConfig {
        c
    }

    pub fn with_config(c: EncoderConfig) -> Self {
        Self {
            enc: None,
            dims: (0, 0),
            target: (c.width as usize, c.height as usize),
            fps: c.fps as f32,
            bitrate_bps: c.bitrate_bps.max(100_000),
            start: std::time::Instant::now(),
            last_ts_ms: 0,
            frame_count: 0,
            bgra: Vec::new(),
            scaled: Vec::new(),
            yuv: I420 { y: vec![], u: vec![], v: vec![] },
            load: (std::time::Instant::now(), 0, std::time::Duration::ZERO),
            downscaled: false,
        }
    }

    fn rebuild(&mut self, w: usize, h: usize) -> Result<()> {
        let fps = (self.fps.round() as u32).max(1);
        let bps = self.bitrate_bps.max(100_000);
        let enc = openh264_mt::MtOpenH264::new(w as u32, h as u32, fps, bps)?;
        crate::control::log(
            crate::control::Level::Info,
            &format!(
                "openh264: initialized {}x{}@{} {} kbps ({} threads/slices)",
                w,
                h,
                fps,
                bps / 1000,
                enc.threads()
            ),
        );
        self.enc = Some(enc);
        self.dims = (w, h);
        self.start = std::time::Instant::now();
        self.last_ts_ms = 0;
        self.frame_count = 0;
        self.yuv = I420 {
            y: vec![0; w * h],
            u: vec![0; w * h / 4],
            v: vec![0; w * h / 4],
        };
        Ok(())
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<u8>> {
        let t_start = std::time::Instant::now();
        let r = self.encode_inner(frame, force_idr);
        self.load.1 += 1;
        self.load.2 += t_start.elapsed();
        if self.load.0.elapsed() >= SW_LOAD_WINDOW {
            let (_, n, tot) = self.load;
            if !self.downscaled && sw_overloaded(n, tot, self.fps) {
                let (fw, fh) = if self.target.0 > 0 { self.target } else { (frame.width as usize, frame.height as usize) };
                let (nw, nh) = sw_fallback_size(fw as u32, fh as u32);
                if (nw as usize, nh as usize) != (fw, fh) {
                    crate::control::log(
                        crate::control::Level::Warn,
                        &format!(
                            "openh264: avg encode {:.1} ms > {:.1} ms budget; lowering output {fw}x{fh} -> {nw}x{nh}",
                            tot.as_secs_f64() * 1000.0 / n as f64,
                            1000.0 / self.fps as f64
                        ),
                    );
                    self.target = (nw as usize, nh as usize);
                    self.downscaled = true;
                }
            }
            self.load = (std::time::Instant::now(), 0, std::time::Duration::ZERO);
        }
        r
    }

    fn codec(&self) -> u8 {
        rv_proto::codec_flags::CODEC_H264
    }
    fn kind(&self) -> EncoderKind {
        EncoderKind::OpenH264
    }
    fn set_bitrate(&mut self, bps: u32) -> Result<bool> {
        let bps = bps.max(100_000);
        self.bitrate_bps = bps;
        if let Some(enc) = self.enc.as_mut() {
            enc.set_bitrate(bps)
        } else {
            Ok(true)
        }
    }
}

impl OpenH264Encoder {
    fn encode_inner(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<u8>> {
        let (fw, fh) = (frame.width as usize, frame.height as usize);
        let (w, h) = if self.target.0 > 0 && self.target.1 > 0 {
            (self.target.0 & !1, self.target.1 & !1)
        } else {
            (fw & !1, fh & !1) // crop to even
        };
        if w == 0 || h == 0 {
            return Err(HostError::Encoder("empty frame".into()));
        }
        if self.enc.is_none() || self.dims != (w, h) {
            self.rebuild(w, h)?;
        }
        let mut raw = std::mem::take(&mut self.bgra);
        frame.read_bgra(&mut raw)?;
        let src: &[u8] = if (w, h) == (fw, fh) {
            &raw
        } else if w <= fw && h <= fh && self.target == (0, 0) {
            let mut c = std::mem::take(&mut self.scaled);
            c.clear();
            for r in 0..h {
                c.extend_from_slice(&raw[r * fw * 4..(r * fw + w) * 4]);
            }
            self.scaled = c;
            &self.scaled
        } else {
            scale_bgra_nearest(&raw, fw, fh, w, h, &mut self.scaled);
            &self.scaled
        };
        let I420 { y, u, v } = &mut self.yuv;
        bgra_to_i420(src, w, h, y, u, v);
        self.bgra = raw;
        let mut ts_ms = self.start.elapsed().as_millis() as i64;
        if self.frame_count > 0 && ts_ms <= self.last_ts_ms {
            ts_ms = self.last_ts_ms + 1;
        }
        self.last_ts_ms = ts_ms;
        self.frame_count += 1;
        let enc = self.enc.as_mut().expect("encoder built");
        enc.encode_i420(&self.yuv.y, &self.yuv.u, &self.yuv.v, ts_ms, force_idr)
    }
}

#[cfg(windows)]
impl VideoEncoder for amf::AmfEncoder {
    fn encode(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<u8>> {
        self.encode_frame(frame, force_idr)
    }
    fn encode_units(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<EncodedUnit>> {
        self.encode_frame_units(frame, force_idr)
    }
    fn poll_units(&mut self, max_wait: std::time::Duration) -> Result<Vec<EncodedUnit>> {
        self.poll_outputs(max_wait)
    }
    fn in_flight(&self) -> usize {
        self.pending_count()
    }
    fn has_async_drain(&self) -> bool {
        self.has_drain_thread()
    }
    fn set_output_callback(&mut self, cb: Option<OutputCallback>) -> bool {
        self.set_direct_sink(cb)
    }
    fn codec(&self) -> u8 {
        VideoEncoder::kind(self).codec_flag()
    }
    fn kind(&self) -> EncoderKind {
        match amf::AmfEncoder::codec(self) {
            amf::AmfCodec::Hevc => EncoderKind::AmfHevc,
            amf::AmfCodec::H264 => EncoderKind::AmfH264,
        }
    }
    fn set_bitrate(&mut self, bps: u32) -> Result<bool> {
        self.set_bitrate_live(bps)
    }
    fn uses_d3d(&self) -> bool {
        // AMF has no system-memory fallback mode; returning false means a runtime
        // failure immediately blocks this AMF kind and falls through to the next HW kind.
        false
    }
    fn set_rate_control_fps(&mut self, fps: u32) -> Result<bool> {
        amf::AmfEncoder::set_rate_control_fps(self, fps)
    }
    fn nv12_capture_size(&self) -> Option<(u32, u32)> {
        amf::AmfEncoder::nv12_capture_size(self)
    }
    fn intra_refresh_cycle(&self) -> Option<u32> {
        amf::AmfEncoder::intra_refresh_cycle(self)
    }
    fn take_skipped(&mut self) -> bool {
        amf::AmfEncoder::take_skipped(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_key_detection() {
        // HEVC: VPS(32) SPS(33) PPS(34) IDR_W_RADL(19) -> key
        let idr = [0, 0, 0, 1, 0x40, 1, 0xAA, 0, 0, 1, 0x42, 1, 0xBB, 0, 0, 1, 0x44, 1, 0xCC, 0, 0, 1, 0x26, 1, 0xDD];
        assert_eq!(annexb_is_key(true, &idr), Some(true));
        // HEVC TRAIL_R (1) -> delta
        let p = [0, 0, 0, 1, 0x02, 1, 0x11, 0x22];
        assert_eq!(annexb_is_key(true, &p), Some(false));
        // HEVC CRA (21) counts as a random access point
        assert_eq!(annexb_is_key(true, &[0, 0, 1, 21 << 1, 1, 0]), Some(true));
        // H.264: SPS(7) PPS(8) IDR(5) -> key; non-IDR slice (1) -> delta
        let h264_idr = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9];
        assert_eq!(annexb_is_key(false, &h264_idr), Some(true));
        assert_eq!(annexb_is_key(false, &[0, 0, 0, 1, 0x41, 9, 9]), Some(false));
        // no slice NAL / garbage
        assert_eq!(annexb_is_key(true, &[1, 2, 3, 4, 5]), None);
        assert_eq!(annexb_is_key(true, &[]), None);
    }

    #[test]
    fn colour_conversion_known_points() {
        // 2x2 white / black / mid-grey
        for (px, ey) in [([255u8, 255, 255, 255], 235i32), ([0, 0, 0, 255], 16), ([128, 128, 128, 255], 126)] {
            let bgra: Vec<u8> = px.iter().cycle().take(16).copied().collect();
            let (mut y, mut u, mut v) = ([0u8; 4], [0u8; 1], [0u8; 1]);
            bgra_to_i420(&bgra, 2, 2, &mut y, &mut u, &mut v);
            assert!((y[0] as i32 - ey).abs() <= 2, "y={} expected {}", y[0], ey);
            assert!((u[0] as i32 - 128).abs() <= 2 && (v[0] as i32 - 128).abs() <= 2);
        }
    }

    #[test]
    fn nv12_known_points() {
        let bgra: Vec<u8> = [255u8, 255, 255, 255].iter().cycle().take(16).copied().collect();
        let mut out = Vec::new();
        bgra_to_nv12(&bgra, 2, 2, &mut out);
        assert_eq!(out.len(), 6);
        assert!((out[0] as i32 - 235).abs() <= 2);
        assert!((out[4] as i32 - 128).abs() <= 2 && (out[5] as i32 - 128).abs() <= 2);
    }

    #[test]
    fn nearest_scale_halves() {
        let src: Vec<u8> = (0..16u8).flat_map(|i| [i, i, i, 255]).collect(); // 4x4
        let mut out = Vec::new();
        scale_bgra_nearest(&src, 4, 4, 2, 2, &mut out);
        assert_eq!(out.len(), 16);
        assert_eq!(out[0], 0);
        assert_eq!(out[4], 2);
        assert_eq!(out[8], 8);
    }

    #[test]
    fn sps_detection() {
        assert!(has_sps(&[0, 0, 0, 1, 0x67, 1, 2], false));
        assert!(!has_sps(&[0, 0, 0, 1, 0x65, 1, 2], false));
        assert!(has_sps(&[0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1], true));
        assert!(!has_sps(&[0, 0, 1, 0x26, 1], true));
        assert!(!has_sps(&[], true));
    }

    /// Encoder that always errors, standing in for a broken hardware MFT.
    struct FailingEncoder;
    impl VideoEncoder for FailingEncoder {
        fn encode(&mut self, _f: &CapturedFrame, _idr: bool) -> Result<Vec<u8>> {
            Err(HostError::Encoder("timeout waiting for METransformNeedInput".into()))
        }
        fn codec(&self) -> u8 {
            rv_proto::codec_flags::CODEC_H264
        }
        fn kind(&self) -> EncoderKind {
            EncoderKind::MfH264Hw
        }
        fn uses_d3d(&self) -> bool {
            true
        }
    }

    /// Mirrors the engine loop: a failing HW encoder is retried without D3D
    /// once, then once all HW kinds are blocked, replaced by OpenH264.
    #[test]
    fn failing_hw_encoder_falls_back_to_openh264() {
        let _g = POLICY_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let f = CapturedFrame::from_bgra(64, 64, vec![90u8; 64 * 64 * 4]);
        clear_policy_state();
        // Simulate non-AMD host where AMF kinds are already unavailable/blocked.
        block_encoder(EncoderKind::AmfHevc);
        block_encoder(EncoderKind::AmfH264);

        let mut e: Box<dyn VideoEncoder> = Box::new(FailingEncoder);
        let mut sup = HwSupervisor::new();
        assert!(e.encode(&f, true).is_err());
        assert!(sup.on_error().is_some(), "first error before output must give up");
        assert_eq!(on_hw_failure(e.kind(), e.uses_d3d(), true), HwFailAction::RetryWithoutD3d);
        assert!(no_d3d(EncoderKind::MfH264Hw));
        assert!(!no_d3d(EncoderKind::MfHevcHw), "other codec keeps its D3D path");
        assert!(!is_blocked(EncoderKind::MfHevcHw));
        // second attempt (also failing) -> next encoder (MF HEVC still untouched)
        let mut sup = HwSupervisor::new();
        assert!(e.encode(&f, true).is_err());
        assert!(sup.on_error().is_some());
        assert_eq!(on_hw_failure(EncoderKind::MfH264Hw, true, true), HwFailAction::NextEncoder);
        assert!(is_blocked(EncoderKind::MfH264Hw) && !is_blocked(EncoderKind::MfHevcHw));
        assert_eq!(on_hw_failure(EncoderKind::MfHevcHw, true, true), HwFailAction::RetryWithoutD3d);
        assert_eq!(on_hw_failure(EncoderKind::MfHevcHw, false, true), HwFailAction::UseSoftware);
        assert!(is_blocked(EncoderKind::MfH264Hw) && is_blocked(EncoderKind::MfHevcHw));
        let cfg = EncoderConfig { width: 64, height: 64, fps: 30, bitrate_bps: 1_000_000, reliable_link: true };
        let mut sw = create_encoder(CodecPref::Auto, EncoderPref::Auto, cfg, &f, &|_| 1_000_000, &mut |_| {}).unwrap();
        assert_eq!(sw.kind(), EncoderKind::OpenH264);
        assert_eq!(sw.codec(), rv_proto::codec_flags::CODEC_H264);
        assert!(sw.encode(&f, true).unwrap().len() > 8);
        clear_policy_state();
    }

    fn clear_policy_state() {
        if let Ok(mut b) = BLOCKED.lock() {
            b.clear();
        }
        if let Ok(mut b) = NO_D3D.lock() {
            b.clear();
        }
    }

    /// Full fallback chain:
    /// AmfHevc -> AmfH264 -> MfHevcHw D3D -> MfH264Hw D3D -> MfHevcHw SysMem -> MfH264Hw SysMem -> OpenH264.
    /// Policy state is global; tests that touch it serialize on `POLICY_TEST`.
    #[test]
    fn fallback_order_full_amf_mf_d3d_sysmem_openh264() {
        let _g = POLICY_TEST.lock().unwrap_or_else(|e| e.into_inner());
        clear_policy_state();
        let (amf_hevc, amf_h264) = (EncoderKind::AmfHevc, EncoderKind::AmfH264);
        let (mf_hevc, mf_h264) = (EncoderKind::MfHevcHw, EncoderKind::MfH264Hw);

        // Pass 0: AMF HEVC fails (uses_d3d=false) -> blocked immediately, move to AMF H.264.
        assert_eq!(on_hw_failure(amf_hevc, false, true), HwFailAction::NextEncoder);
        assert!(is_blocked(amf_hevc) && !is_blocked(amf_h264));
        assert!(!hw_exhausted(true));

        // Pass 0: AMF H.264 fails (uses_d3d=false) -> blocked immediately, move to MF HEVC D3D.
        assert_eq!(on_hw_failure(amf_h264, false, true), HwFailAction::NextEncoder);
        assert!(is_blocked(amf_h264) && !is_blocked(mf_hevc));
        assert!(!hw_exhausted(true));

        // Pass 1: MF HEVC D3D fails -> demoted to sysmem, MF H.264 D3D keeps D3D.
        assert_eq!(on_hw_failure(mf_hevc, true, true), HwFailAction::RetryWithoutD3d);
        assert!(no_d3d(mf_hevc) && !no_d3d(mf_h264));

        // Pass 1: MF H.264 D3D fails -> demoted to sysmem.
        assert_eq!(on_hw_failure(mf_h264, true, true), HwFailAction::RetryWithoutD3d);
        assert!(no_d3d(mf_h264));

        // Pass 2: MF HEVC sysmem fails -> blocked, MF H.264 sysmem still available.
        assert_eq!(on_hw_failure(mf_hevc, false, true), HwFailAction::NextEncoder);
        assert!(!hw_exhausted(true));

        // Pass 2: MF H.264 sysmem fails -> all HW kinds exhausted -> OpenH264.
        assert_eq!(on_hw_failure(mf_h264, false, true), HwFailAction::UseSoftware);
        assert!(hw_exhausted(true));

        // Client without HEVC: only AMF H.264 + MF H.264 count.
        clear_policy_state();
        assert_eq!(on_hw_failure(amf_h264, false, false), HwFailAction::NextEncoder);
        assert!(!hw_exhausted(false));
        assert_eq!(on_hw_failure(mf_h264, true, false), HwFailAction::RetryWithoutD3d);
        assert_eq!(on_hw_failure(mf_h264, false, false), HwFailAction::UseSoftware);
        assert!(hw_exhausted(false) && !hw_exhausted(true));
        clear_policy_state();
    }

    static POLICY_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn supervisor_silent_hw_gives_up_after_one_second() {
        use std::time::Duration;
        let mut s = HwSupervisor::new();
        assert!(s.on_empty(Duration::from_millis(900)).is_none());
        assert!(s.on_empty(Duration::from_millis(1100)).is_some());
        let mut s = HwSupervisor::new();
        s.on_output();
        assert!(s.on_empty(Duration::from_secs(5)).is_none());
        assert!(s.on_error().is_none());
    }

    #[test]
    fn software_caps() {
        assert_eq!(cap_software(2800, 1752, 120), (1726, 1080, 60));
        assert_eq!(cap_software(1920, 1080, 30), (1920, 1080, 30));
        assert_eq!(cap_software(1280, 721, 60), (1280, 720, 60));
    }

    #[test]
    fn sw_fallback_math() {
        assert_eq!(sw_fallback_size(1920, 1200), (1280, 800));
        assert_eq!(sw_fallback_size(1920, 1080), (1280, 720));
        assert_eq!(sw_fallback_size(1024, 768), (1024, 768));
        assert!(sw_overloaded(60, std::time::Duration::from_millis(60 * 20), 60.0));
        assert!(!sw_overloaded(60, std::time::Duration::from_millis(60 * 10), 60.0));
    }

    #[test]
    fn kind_names() {
        assert_eq!(EncoderKind::AmfHevc.name(), "amf-hevc-hw");
        assert_eq!(EncoderKind::AmfH264.name(), "amf-h264-hw");
        assert_eq!(EncoderKind::MfHevcHw.name(), "mf-hevc-hw");
        assert_eq!(EncoderKind::MfH264Hw.name(), "mf-h264-hw");
        assert_eq!(EncoderKind::OpenH264.name(), "openh264");

        assert_eq!(EncoderKind::AmfHevc.codec_flag(), rv_proto::codec_flags::CODEC_H265);
        assert_eq!(EncoderKind::AmfH264.codec_flag(), rv_proto::codec_flags::CODEC_H264);
        assert_eq!(EncoderKind::AmfHevc.slider_codec(), rv_session::Codec::Hevc);
        assert_eq!(EncoderKind::AmfH264.slider_codec(), rv_session::Codec::H264);
    }

    #[test]
    fn factory_falls_back_to_software() {
        let f = CapturedFrame::from_bgra(64, 64, vec![90u8; 64 * 64 * 4]);
        let mut logs = Vec::new();
        let cfg = EncoderConfig { width: 64, height: 64, fps: 30, bitrate_bps: 1_000_000, reliable_link: true };
        let r = create_encoder(CodecPref::Auto, EncoderPref::Sw, cfg, &f, &|_| 1_000_000, &mut |m| logs.push(m.to_string()));
        let mut e = r.unwrap();
        assert_eq!(e.kind(), EncoderKind::OpenH264);
        assert!(e.encode(&f, true).unwrap().len() > 8);
        let hw = create_encoder(CodecPref::Auto, EncoderPref::Hw, cfg, &f, &|_| 1_000_000, &mut |_| {});
        assert!(hw.is_err());
    }

    #[test]
    fn openh264_produces_idr_annexb_and_updates_bitrate_live() {
        let (w, h) = (128u32, 64u32);
        let mut px = Vec::new();
        for i in 0..w * h {
            px.extend_from_slice(&[(i % 256) as u8, 40, 200, 255]);
        }
        let f = CapturedFrame::from_bgra(w, h, px);
        let mut e = OpenH264Encoder::new(30, 2_000_000);
        let out = e.encode(&f, true).unwrap();
        assert!(out.len() > 16, "got {} bytes", out.len());
        assert_eq!(&out[..4], &[0, 0, 0, 1]);
        assert!(e.set_bitrate(4_000_000).unwrap());
        let p = e.encode(&f, false).unwrap();
        assert!(!p.is_empty());
    }
}
