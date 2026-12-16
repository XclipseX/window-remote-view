//! Native AMD AMF DX11 hardware video encoder (`amfrt64.dll`) for HEVC and H.264.
//!
//! Uses pure FFI bindings in [`super::amf_ffi`] (zero AMF SDK or C/C++ build dependencies).
//! Input path (all on the capture `ID3D11Device` with multithread protection enabled):
//! - Primary (HEVC, same-size 8-bit SDR): feeds `capture_win`'s 2-slot BGRA `copy_ring` texture
//!   directly into `AMFContext::CreateSurfaceFromDX11Native` (`AMF_SURFACE_BGRA`, BT.709 Full Range),
//!   letting VCN 4 convert BGRA -> NV12 internally inside the ASIC with zero `VideoProcessorBlt`
//!   and zero extra VRAM `CopyResource`. Falls back to `D3dBgraRing` if direct wrapping fails.
//! - Scaling / H.264 / fallback: `ID3D11VideoProcessor` converts BGRA8 -> NV12 (BT.709 studio
//!   range) and scales into a 4-texture ring (`DXGI_FORMAT_NV12`).

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::mem::ManuallyDrop;

#[cfg(windows)]
use windows::core::Interface;
#[cfg(windows)]
use windows::Win32::Foundation::{RECT, SIZE};
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::*;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::Common::*;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

#[cfg(windows)]
use super::amf_ffi::*;
#[cfg(windows)]
use super::EncoderConfig;
#[cfg(windows)]
use crate::capture::CapturedFrame;
#[cfg(windows)]
use crate::{HostError, Result};

/// Hardware codec handled by [`AmfEncoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmfCodec {
    Hevc,
    H264,
}

impl AmfCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            AmfCodec::Hevc => "hevc",
            AmfCodec::H264 => "h264",
        }
    }
}

/// Computes a tight, low-latency VBV buffer size (in bits) that still leaves
/// enough headroom for crisp IDR keyframes without QP=51 overshoot.
#[cfg_attr(not(windows), allow(dead_code))]
fn vbv_buffer_bits(bps: u32, fps: u32) -> i64 {
    let per_sec = (bps as i64).max(200_000);
    let per_frame = per_sec / (fps.max(1) as i64);
    (per_sec / 4).max(per_frame * 4).max(512_000)
}

/// Periodic GOP length in frames (long enough to avoid periodic IDR spikes while
/// staying well within every AMD driver's accepted property range).
#[cfg_attr(not(windows), allow(dead_code))]
fn gop_frames_for_fps(fps: u32) -> i64 {
    (fps.max(1) as i64 * 10).clamp(60, 1200)
}

/// Per-frame refresh count (CTBs for HEVC at 64x64, MBs for H.264 at 16x16) that covers the whole picture
/// in `cycle_frames` frames, and the cycle that integer rounding really yields. Pure, unit-tested.
#[cfg_attr(not(windows), allow(dead_code))]
fn intra_refresh_units(codec: AmfCodec, width: u32, height: u32, cycle_frames: u32) -> (i64, u32) {
    let blk = match codec {
        AmfCodec::Hevc => 64u32,
        AmfCodec::H264 => 16,
    };
    let total = u64::from(width.div_ceil(blk)) * u64::from(height.div_ceil(blk));
    let per = total.div_ceil(u64::from(cycle_frames.max(1))).max(1);
    let real_cycle = total.div_ceil(per).max(1) as u32;
    (per as i64, real_cycle)
}

/// Caps a single Access Unit size (in bits). This is a rate-control *buffer* limit, not a quality
/// knob: it must leave room for an IDR / scroll / scene-cut frame, which at the same QP is several
/// times the average frame (a 2800x1752 IDR at QP<=36 is typically 150-400 KB). The old 1.5x
/// average (~73 KB) forced AMF to quantise IDRs far coarser than MaxQP allows ("blurry then refine").
/// USB (`reliable`, PC-VBR, ring-buffered receiver) gets 6x, Wi-Fi/LAN 4x; never below 400 kbit.
#[cfg_attr(not(windows), allow(dead_code))]
fn max_au_size_bits(bps: u32, fps: u32, reliable: bool) -> i64 {
    let per_frame = (bps as i64).max(200_000) / (fps.max(1) as i64);
    let mult = if reliable { 6 } else { 4 };
    (per_frame * mult).clamp(400_000, 100_000_000)
}

/// Content frame rate (fps) the rate controller should assume given the measured delivered rate:
/// follows `measured` within `[MIN_RC_FPS, target]`, rounded up to a multiple of 5 so tiny jitter
/// does not cause a property write every window.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn rate_control_fps_for(measured: f64, target: u32) -> u32 {
    let target = target.max(1);
    let lo = MIN_RC_FPS.min(target);
    let m = measured.max(0.0);
    let r = ((m / 5.0).ceil() as u32).saturating_mul(5);
    r.clamp(lo, target)
}

/// Lowest frame rate the rate controller is told about (idle floor repeats are nearly free).
#[cfg_attr(not(windows), allow(dead_code))]
pub const MIN_RC_FPS: u32 = 30;

/// VUI colour fields of an HEVC SPS (the parts that decide how a decoder interprets the pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcVui {
    pub vui_present: bool,
    pub signal_type_present: bool,
    pub full_range: bool,
    /// (colour_primaries, transfer_characteristics, matrix_coeffs) when `colour_description_present_flag`.
    pub colour: Option<(u8, u8, u8)>,
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.d.get(self.pos / 8)?;
        let b = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(u32::from(b))
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.d.len() * 8).then_some(())
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)) as u32)
    }
}

/// Parses the VUI colour description out of one HEVC SPS NAL unit (2-byte NAL header included).
/// Returns `None` for SPS features this small parser does not follow (sub-layers, scaling lists,
/// PCM, predicted RPS) or on truncated data; callers treat that as "could not verify".
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_hevc_sps_vui(nal: &[u8]) -> Option<HevcVui> {
    if nal.len() < 3 {
        return None;
    }
    // Remove emulation prevention bytes (00 00 03 -> 00 00).
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut zeros = 0u32;
    for &b in &nal[2..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp.push(b);
    }
    let mut r = Bits { d: &rbsp, pos: 0 };
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3)?;
    r.skip(1)?; // temporal_id_nesting
    if max_sub_layers_minus1 != 0 {
        return None;
    }
    r.skip(96)?; // profile_tier_level (general part only)
    r.ue()?; // sps_seq_parameter_set_id
    if r.ue()? == 3 {
        r.skip(1)?; // separate_colour_plane_flag
    }
    r.ue()?; // width
    r.ue()?; // height
    if r.bit()? == 1 {
        for _ in 0..4 {
            r.ue()?; // conformance window offsets
        }
    }
    r.ue()?; // bit_depth_luma_minus8
    r.ue()?; // bit_depth_chroma_minus8
    let log2_poc = r.ue()? + 4;
    r.skip(1)?; // sps_sub_layer_ordering_info_present_flag
    for _ in 0..3 {
        r.ue()?; // max_dec_pic_buffering / num_reorder / max_latency_increase (single sub-layer)
    }
    for _ in 0..6 {
        r.ue()?; // log2 coding / transform block sizes, hierarchy depths
    }
    if r.bit()? == 1 {
        return None; // scaling_list_enabled_flag
    }
    r.skip(2)?; // amp_enabled_flag, sample_adaptive_offset_enabled_flag
    if r.bit()? == 1 {
        return None; // pcm_enabled_flag
    }
    let num_st_rps = r.ue()?;
    for i in 0..num_st_rps {
        if i != 0 && r.bit()? == 1 {
            return None; // inter_ref_pic_set_prediction_flag
        }
        let neg = r.ue()?;
        let pos = r.ue()?;
        if neg > 16 || pos > 16 {
            return None;
        }
        for _ in 0..(neg + pos) {
            r.ue()?; // delta_poc_minus1
            r.skip(1)?; // used_by_curr_pic_flag
        }
    }
    if r.bit()? == 1 {
        // long_term_ref_pics_present_flag
        let n = r.ue()?;
        if n > 32 {
            return None;
        }
        for _ in 0..n {
            r.skip(log2_poc as usize)?;
            r.skip(1)?;
        }
    }
    r.skip(2)?; // sps_temporal_mvp_enabled_flag, strong_intra_smoothing_enabled_flag
    if r.bit()? == 0 {
        return Some(HevcVui { vui_present: false, signal_type_present: false, full_range: false, colour: None });
    }
    if r.bit()? == 1 {
        // aspect_ratio_info_present_flag
        if r.bits(8)? == 255 {
            r.skip(32)?;
        }
    }
    if r.bit()? == 1 {
        r.skip(1)?; // overscan_appropriate_flag
    }
    if r.bit()? == 0 {
        return Some(HevcVui { vui_present: true, signal_type_present: false, full_range: false, colour: None });
    }
    r.skip(3)?; // video_format
    let full_range = r.bit()? == 1;
    let colour = if r.bit()? == 1 {
        Some((r.bits(8)? as u8, r.bits(8)? as u8, r.bits(8)? as u8))
    } else {
        None
    };
    Some(HevcVui { vui_present: true, signal_type_present: true, full_range, colour })
}

/// First HEVC SPS NAL unit (type 33, with its 2-byte header) of an Annex-B stream.
#[cfg_attr(not(windows), allow(dead_code))]
fn find_hevc_sps_nal(annex_b: &[u8]) -> Option<&[u8]> {
    let n = annex_b.len();
    let mut i = 0usize;
    while i + 4 < n {
        let sc = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
            4
        } else {
            i += 1;
            continue;
        };
        let start = i + sc;
        if start >= n {
            break;
        }
        if (annex_b[start] >> 1) & 0x3F == 33 {
            let mut end = start + 1;
            while end + 3 <= n {
                if annex_b[end] == 0
                    && annex_b[end + 1] == 0
                    && (annex_b[end + 2] == 1 || (end + 3 < n && annex_b[end + 2] == 0 && annex_b[end + 3] == 1))
                {
                    break;
                }
                end += 1;
            }
            return Some(&annex_b[start..end.min(n)]);
        }
        i = start + 1;
    }
    None
}

/// `(width, height)` rounded up to the 64x16 alignment VCN uses for NV12 surfaces.
#[cfg_attr(not(windows), allow(dead_code))]
fn nv12_aligned(w: u32, h: u32) -> (u32, u32) {
    ((w + 63) & !63, (h + 15) & !15)
}

/// Extracts the first HEVC SPS NAL unit (type 33, up to 64 bytes) from an
/// Annex-B bitstream for one-time startup diagnostic logging.
#[cfg_attr(not(windows), allow(dead_code))]
fn extract_hevc_sps_hex(annex_b: &[u8]) -> Option<String> {
    let nal = find_hevc_sps_nal(annex_b)?;
    let slice = &nal[..nal.len().min(64)];
    let mut hex = String::with_capacity(slice.len() * 2);
    for b in slice {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

#[cfg(windows)]
fn in_size_matches(sample: &CapturedFrame, cfg: &EncoderConfig) -> bool {
    (sample.width, sample.height) == (cfg.width, cfg.height) && sample.texture().is_some_and(is_8bit_sdr_bgra)
}

#[cfg(windows)]
/// Ring slots per NV12 / BGRA ring: MAX_PIPELINE_DEPTH (4) frames in AMF + the engine's retained `last_frame`
/// + the slot being written + 1 spare. Slots are additionally lease-tracked (see `crate::gpu_sync`).
const RING_LEN: usize = 8;
#[cfg(windows)]
const QUERY_TIMEOUT_MS: i64 = 4;
/// `QueryOutput` timeout in pipelined legacy-poll mode: polls must return quickly so the next frame is submitted on time.
#[cfg(windows)]
const PIPELINE_QUERY_TIMEOUT_MS: i64 = 1;
/// `QueryOutput` timeout for the dedicated background drain thread: the driver blocks inside
/// `QueryOutput` until VCN finishes (zero busy-spin) and wakes at most every 4 ms to check shutdown.
#[cfg(windows)]
const DRAIN_QUERY_TIMEOUT_MS: i64 = 4;
/// Default number of frames the encoder may hold at once in pipelined mode (submit N+1 while N is encoding).
pub const DEFAULT_PIPELINE_DEPTH: usize = 2;
/// Largest accepted depth (`RING_LEN` must stay >= depth + 4: in flight + retained frame + being written).
pub const MAX_PIPELINE_DEPTH: usize = 4;

/// Parses `RV_AMF_PIPELINE_DEPTH`: 1..=4, anything else (or unset) = [`DEFAULT_PIPELINE_DEPTH`].
pub fn parse_pipeline_depth(v: Option<&str>) -> usize {
    v.and_then(|t| t.trim().parse::<usize>().ok())
        .filter(|d| (1..=MAX_PIPELINE_DEPTH).contains(d))
        .unwrap_or(DEFAULT_PIPELINE_DEPTH)
}

/// Pipeline depth in effect: the benchmark's A/B override, else `RV_AMF_PIPELINE_DEPTH` (1..=4, default 2).
pub fn pipeline_depth() -> usize {
    crate::bench::amf_depth_override().unwrap_or_else(|| parse_pipeline_depth(std::env::var("RV_AMF_PIPELINE_DEPTH").ok().as_deref()))
}

/// AMF pipelining (submit the next frame while the previous one is still encoding). On by default;
/// `RV_AMF_PIPELINE=0` (or `off`/`false`/`no`) restores the synchronous submit-then-wait behaviour, and the
/// benchmark can force either for an A/B phase.
pub fn pipeline_enabled() -> bool {
    if let Some(v) = crate::bench::amf_pipeline_override() {
        return v;
    }
    !matches!(
        std::env::var("RV_AMF_PIPELINE").ok().as_deref().map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

/// Parses `RV_AMF_DRAIN`: on by default; `0`/`off`/`false`/`no`/`old` reverts to legacy polling on the video thread.
pub fn parse_drain_enabled(v: Option<&str>) -> bool {
    !matches!(
        v.map(|t| t.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "false" | "no" | "old")
    )
}

/// Dedicated AMF output drain thread (ADR-0015). Decouples `QueryOutput` from the capture/submit cadence
/// so fast VCN completions (Balanced/Turbo power modes) are never delayed into the next frame period.
/// `RV_AMF_DRAIN=0|off|old` reverts to legacy polling; benchmark phase `gradient/G` forces it off for A/B.
pub fn drain_thread_enabled() -> bool {
    if let Some(v) = crate::bench::amf_drain_override() {
        return v;
    }
    parse_drain_enabled(std::env::var("RV_AMF_DRAIN").ok().as_deref())
}

#[cfg(windows)]
fn query_timeout_ms() -> i64 {
    if !pipeline_enabled() {
        QUERY_TIMEOUT_MS
    } else if drain_thread_enabled() {
        DRAIN_QUERY_TIMEOUT_MS
    } else {
        PIPELINE_QUERY_TIMEOUT_MS
    }
}

/// A frame submitted to the encoder whose output has not been read yet.
#[cfg(windows)]
struct PendingFrame {
    seq: u64,
    key: bool,
    submitted: std::time::Instant,
    /// Keeps the input texture's ring slot reserved until AMF returned this frame's output (the VCN
    /// reads the texture until then; rewriting it earlier tears the picture).
    _lease: Option<crate::gpu_sync::Lease>,
}

/// Raw `AMFComponent` pointer wrapper moved to the dedicated drain thread.
///
/// SAFETY: `DrainWorker` is the first field of `AmfEncoder` and joins its thread in `Drop`
/// BEFORE `AmfComponentHandle::drop` calls `Terminate` + `Release`. AMD AMF explicitly supports
/// calling `QueryOutput` from a dedicated polling thread concurrently with `SubmitInput`.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct SendCompPtr(*mut AMFComponent);

#[cfg(windows)]
unsafe impl Send for SendCompPtr {}

#[cfg(windows)]
enum DrainMsg {
    Output {
        data: Vec<u8>,
        key: bool,
        submitted: std::time::Instant,
        vcn_done: std::time::Instant,
    },
    Error(String),
}

#[cfg(windows)]
struct DrainState {
    pending: std::collections::VecDeque<PendingFrame>,
    stop: bool,
}

#[cfg(windows)]
struct DrainShared {
    state: std::sync::Mutex<DrainState>,
    cvar: std::sync::Condvar,
    /// Total frames submitted whose output has not yet been handed back to the video thread
    /// (equals `pending.len() + ready_in_channel`).
    uncollected: std::sync::atomic::AtomicUsize,
}

/// Dedicated background thread calling `AMFComponent::QueryOutput` independently of the capture/submit loop.
///
/// Sleeps on `Condvar` when `pending` is empty (0% CPU on static/Silent), and relies on AMF's
/// `HevcQueryTimeout` (`DRAIN_QUERY_TIMEOUT_MS`) inside the driver while frames are in flight.
#[cfg(windows)]
struct DrainWorker {
    shared: std::sync::Arc<DrainShared>,
    rx: std::sync::mpsc::Receiver<DrainMsg>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl DrainWorker {
    fn spawn(comp: *mut AMFComponent) -> Option<Self> {
        let shared = std::sync::Arc::new(DrainShared {
            state: std::sync::Mutex::new(DrainState {
                pending: std::collections::VecDeque::new(),
                stop: false,
            }),
            cvar: std::sync::Condvar::new(),
            uncollected: std::sync::atomic::AtomicUsize::new(0),
        });
        let (tx, rx) = std::sync::mpsc::channel::<DrainMsg>();
        let sh = shared.clone();
        let ptr = SendCompPtr(comp);
        let handle = std::thread::Builder::new()
            .name("rv-amf-drain".into())
            .spawn(move || Self::run(ptr, sh, tx))
            .ok()?;
        Some(Self { shared, rx, handle: Some(handle) })
    }

    fn run(comp: SendCompPtr, shared: std::sync::Arc<DrainShared>, tx: std::sync::mpsc::Sender<DrainMsg>) {
        let mut quick_repeats = 0u32;
        loop {
            {
                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                while !st.stop && st.pending.is_empty() {
                    st = shared.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.stop {
                    break;
                }
            }
            let call = std::time::Instant::now();
            let (res, maybe_data) = unsafe {
                let mut data: *mut AMFData = std::ptr::null_mut();
                let r = ((*(*comp.0).pVtbl).QueryOutput)(comp.0, &mut data);
                if r == AMF_OK && !data.is_null() {
                    (r, Some(AmfDataHandle(data)))
                } else {
                    (r, None)
                }
            };
            match (res, maybe_data) {
                (AMF_OK, Some(data)) => {
                    // Stamp completion immediately when VCN delivers the output, before buffer copy or channel handoff.
                    let vcn_done = std::time::Instant::now();
                    quick_repeats = 0;
                    let bytes = match data.query_buffer() {
                        Ok(buf) => buf.copy_bytes_with_headroom(256),
                        Err(e) => {
                            let _ = tx.send(DrainMsg::Error(e.to_string()));
                            break;
                        }
                    };
                    drop(data);
                    let popped = {
                        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        let p = st.pending.pop_front();
                        // Wake any submitter waiting on backpressure; `_lease` drops right here so the ring slot is freed immediately.
                        shared.cvar.notify_all();
                        p
                    };
                    // Never drop an encoded output: losing a P frame corrupts the reference chain (frozen blocks).
                    // Because `push_pending` runs before `SubmitInput`, `popped` is matched in strict FIFO order.
                    let (key, submitted) = popped.as_ref().map_or((false, vcn_done), |p| (p.key, p.submitted));
                    if popped.is_none() {
                        shared.uncollected.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    drop(popped);
                    if tx.send(DrainMsg::Output { data: bytes, key, submitted, vcn_done }).is_err() {
                        break;
                    }
                }
                (AMF_REPEAT, _) => {
                    // Driver normally blocks inside QueryOutput for DRAIN_QUERY_TIMEOUT_MS.
                    // Only sleep briefly if a runtime returns immediately (never busy-spin).
                    if call.elapsed() >= std::time::Duration::from_micros(200) {
                        quick_repeats = 0;
                        continue;
                    }
                    quick_repeats = quick_repeats.saturating_add(1);
                    if quick_repeats <= 2 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(300));
                    }
                }
                (AMF_EOF, _) | (AMF_OK, None) => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                (other, _) => {
                    let _ = tx.send(DrainMsg::Error(format!(
                        "amf: Component::QueryOutput: {} ({other})",
                        result_name(other)
                    )));
                    break;
                }
            }
        }
    }

    fn push_pending(&self, p: PendingFrame) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.push_back(p);
        }
        self.shared.uncollected.fetch_add(1, std::sync::atomic::Ordering::Release);
        self.shared.cvar.notify_one();
    }

    /// Removes a pre-pushed `PendingFrame` whose `SubmitInput` did not accept the frame.
    fn cancel_pending(&self, seq: u64) -> Option<PendingFrame> {
        let removed = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = st.pending.iter().rposition(|p| p.seq == seq) {
                st.pending.remove(pos)
            } else {
                None
            }
        };
        if removed.is_some() {
            self.note_collected();
            self.shared.cvar.notify_all();
        }
        removed
    }

    fn pending_len(&self) -> usize {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).pending.len()
    }

    fn uncollected_len(&self) -> usize {
        self.shared.uncollected.load(std::sync::atomic::Ordering::Acquire)
    }

    fn oldest_pending_elapsed(&self) -> Option<std::time::Duration> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .front()
            .map(|p| p.submitted.elapsed())
    }

    fn clear_pending(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending.clear();
        self.shared.uncollected.store(0, std::sync::atomic::Ordering::Release);
    }

    fn note_collected(&self) {
        let mut cur = self.shared.uncollected.load(std::sync::atomic::Ordering::Acquire);
        while cur > 0 {
            match self.shared.uncollected.compare_exchange_weak(
                cur,
                cur - 1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }
}

#[cfg(windows)]
impl Drop for DrainWorker {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.pending.clear();
        }
        self.shared.cvar.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(windows)]
fn log(level: crate::control::Level, msg: &str) {
    crate::control::log(level, msg);
}

#[cfg(windows)]
fn d3d_err(ctx: &str, e: windows::core::Error) -> HostError {
    HostError::Encoder(format!("amf: {ctx}: {e}"))
}

#[cfg(windows)]
fn amf_err(ctx: &str, res: AmfResult) -> HostError {
    HostError::Encoder(format!("amf: {ctx}: {} ({res})", result_name(res)))
}

// --------------------------------------------------------------------------
// RAII wrappers for AMF COM-style interfaces
// --------------------------------------------------------------------------

#[cfg(windows)]
struct AmfContextHandle(*mut AMFContext);

#[cfg(windows)]
impl AmfContextHandle {
    fn create(factory: *mut AMFFactory) -> Result<Self> {
        unsafe {
            let mut ctx: *mut AMFContext = std::ptr::null_mut();
            let res = ((*(*factory).pVtbl).CreateContext)(factory, &mut ctx);
            if res != AMF_OK || ctx.is_null() {
                return Err(amf_err("Factory::CreateContext", res));
            }
            Ok(Self(ctx))
        }
    }

    #[inline]
    fn as_ptr(&self) -> *mut AMFContext {
        self.0
    }

    fn init_dx11(&self, dev_raw: *mut c_void, version: AMF_DX_VERSION) -> AmfResult {
        unsafe { ((*(*self.0).pVtbl).InitDX11)(self.0, dev_raw, version) }
    }

    fn create_surface_from_dx11_native(&self, tex_raw: *mut c_void) -> Result<AmfSurfaceHandle> {
        unsafe {
            let mut surf: *mut AMFSurface = std::ptr::null_mut();
            let res = ((*(*self.0).pVtbl).CreateSurfaceFromDX11Native)(
                self.0,
                tex_raw,
                &mut surf,
                std::ptr::null_mut(),
            );
            if res != AMF_OK || surf.is_null() {
                return Err(amf_err("Context::CreateSurfaceFromDX11Native", res));
            }
            Ok(AmfSurfaceHandle(surf))
        }
    }
}

#[cfg(windows)]
impl Drop for AmfContextHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                let _ = ((*(*self.0).pVtbl).Terminate)(self.0);
                let _ = ((*(*self.0).pVtbl).Release)(self.0);
                self.0 = std::ptr::null_mut();
            }
        }
    }
}

/// Whether AMF can create encoder component `component_id` on `device` (used by the encoder-limits
/// test to report AV1 availability without changing the streaming path).
#[cfg(windows)]
pub fn probe_encoder_component(device: &ID3D11Device, component_id: &str) -> std::result::Result<(), String> {
    let lib = AmfLibrary::global().map_err(|e| e.to_string())?;
    let context = AmfContextHandle::create(lib.factory()).map_err(|e| e.to_string())?;
    let mut r = context.init_dx11(device.as_raw(), AMF_DX11_1);
    if r != AMF_OK {
        r = context.init_dx11(device.as_raw(), AMF_DX11_0);
    }
    if r != AMF_OK {
        return Err(format!("InitDX11: {}", result_name(r)));
    }
    AmfComponentHandle::create(lib.factory(), &context, component_id).map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(windows)]
struct AmfComponentHandle(*mut AMFComponent);

#[cfg(windows)]
impl AmfComponentHandle {
    fn create(factory: *mut AMFFactory, ctx: &AmfContextHandle, component_id: &str) -> Result<Self> {
        unsafe {
            let id = wide_nul(component_id);
            let mut comp: *mut AMFComponent = std::ptr::null_mut();
            let res = ((*(*factory).pVtbl).CreateComponent)(factory, ctx.as_ptr(), id.as_ptr(), &mut comp);
            if res != AMF_OK || comp.is_null() {
                return Err(amf_err(&format!("Factory::CreateComponent({component_id})"), res));
            }
            Ok(Self(comp))
        }
    }

    fn set_property(&self, name: &str, value: AMFVariantStruct) -> AmfResult {
        unsafe {
            let w = wide_nul(name);
            ((*(*self.0).pVtbl).SetProperty)(self.0, w.as_ptr(), value)
        }
    }

    fn set_property_w(&self, name_w: &[u16], value: AMFVariantStruct) -> AmfResult {
        unsafe { ((*(*self.0).pVtbl).SetProperty)(self.0, name_w.as_ptr(), value) }
    }

    /// Reads an integer / bool property back (`None` when unsupported or another type).
    fn get_i64(&self, name: &str) -> Option<i64> {
        unsafe {
            let w = wide_nul(name);
            let mut v = AMFVariantStruct::empty();
            let r = ((*(*self.0).pVtbl).GetProperty)(self.0, w.as_ptr(), &mut v);
            if r != AMF_OK {
                return None;
            }
            match v.variant_type {
                AMF_VARIANT_INT64 => Some(v.value.int64_value),
                AMF_VARIANT_BOOL => Some(i64::from(v.value.bool_value != 0)),
                _ => None,
            }
        }
    }

    /// Reads an `AMFBuffer` interface property (e.g. `HevcExtraData` / `ExtraData`).
    fn get_extradata_bytes(&self, name: &str) -> Option<Vec<u8>> {
        unsafe {
            let w = wide_nul(name);
            let mut v = AMFVariantStruct::empty();
            let r = ((*(*self.0).pVtbl).GetProperty)(self.0, w.as_ptr(), &mut v);
            if r != AMF_OK || v.variant_type != AMF_VARIANT_INTERFACE || v.value.interface_value.is_null() {
                return None;
            }
            let iface = v.value.interface_value;
            let mut buf_raw: *mut c_void = std::ptr::null_mut();
            let qi = ((*(*iface).pVtbl).QueryInterface)(iface, &IID_AMF_BUFFER, &mut buf_raw);
            let _ = ((*(*iface).pVtbl).Release)(iface);
            if qi != AMF_OK || buf_raw.is_null() {
                return None;
            }
            let buf = AmfBufferHandle(buf_raw as *mut AMFBuffer);
            let bytes = buf.copy_bytes_with_headroom(0);
            (!bytes.is_empty()).then_some(bytes)
        }
    }

    fn init(&self, format: AMF_SURFACE_FORMAT, width: i32, height: i32) -> Result<()> {
        unsafe {
            let res = ((*(*self.0).pVtbl).Init)(self.0, format, width, height);
            if res != AMF_OK {
                return Err(amf_err("Component::Init", res));
            }
            Ok(())
        }
    }

    #[inline]
    fn as_ptr(&self) -> *mut AMFComponent {
        self.0
    }

    fn submit_input(&self, data: *mut AMFData) -> AmfResult {
        unsafe { ((*(*self.0).pVtbl).SubmitInput)(self.0, data) }
    }

    fn query_output(&self) -> (AmfResult, Option<AmfDataHandle>) {
        unsafe {
            let mut data: *mut AMFData = std::ptr::null_mut();
            let res = ((*(*self.0).pVtbl).QueryOutput)(self.0, &mut data);
            if res == AMF_OK && !data.is_null() {
                (res, Some(AmfDataHandle(data)))
            } else {
                (res, None)
            }
        }
    }
}

#[cfg(windows)]
impl Drop for AmfComponentHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                let _ = ((*(*self.0).pVtbl).Terminate)(self.0);
                let _ = ((*(*self.0).pVtbl).Release)(self.0);
                self.0 = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
struct AmfSurfaceHandle(*mut AMFSurface);

#[cfg(windows)]
impl AmfSurfaceHandle {
    #[inline]
    fn as_data_ptr(&self) -> *mut AMFData {
        self.0 as *mut AMFData
    }

    fn set_pts(&self, pts: amf_pts) {
        unsafe {
            ((*(*self.0).pVtbl).SetPts)(self.0, pts);
        }
    }

    fn set_duration(&self, duration: amf_pts) {
        unsafe {
            ((*(*self.0).pVtbl).SetDuration)(self.0, duration);
        }
    }

    fn set_property_w(&self, name_w: &[u16], value: AMFVariantStruct) -> AmfResult {
        unsafe { ((*(*self.0).pVtbl).SetProperty)(self.0, name_w.as_ptr(), value) }
    }

    fn set_crop(&self, x: i32, y: i32, w: i32, h: i32) -> AmfResult {
        unsafe { ((*(*self.0).pVtbl).SetCrop)(self.0, x, y, w, h) }
    }
}

#[cfg(windows)]
impl Drop for AmfSurfaceHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                let _ = ((*(*self.0).pVtbl).Release)(self.0);
                self.0 = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
struct AmfDataHandle(*mut AMFData);

#[cfg(windows)]
impl AmfDataHandle {
    fn query_buffer(&self) -> Result<AmfBufferHandle> {
        unsafe {
            let mut raw: *mut c_void = std::ptr::null_mut();
            let res = ((*(*self.0).pVtbl).QueryInterface)(self.0, &IID_AMF_BUFFER, &mut raw);
            if res != AMF_OK || raw.is_null() {
                return Err(amf_err("Data::QueryInterface(AMFBuffer)", res));
            }
            Ok(AmfBufferHandle(raw as *mut AMFBuffer))
        }
    }
}

#[cfg(windows)]
impl Drop for AmfDataHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                let _ = ((*(*self.0).pVtbl).Release)(self.0);
                self.0 = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(windows)]
struct AmfBufferHandle(*mut AMFBuffer);

#[cfg(windows)]
impl AmfBufferHandle {
    fn copy_bytes_with_headroom(&self, headroom: usize) -> Vec<u8> {
        unsafe {
            let len = ((*(*self.0).pVtbl).GetSize)(self.0);
            if len == 0 {
                return Vec::new();
            }
            let ptr = ((*(*self.0).pVtbl).GetNative)(self.0);
            if ptr.is_null() {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(len + headroom);
            out.extend_from_slice(std::slice::from_raw_parts(ptr as *const u8, len));
            out
        }
    }
}

#[cfg(windows)]
impl Drop for AmfBufferHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                let _ = ((*(*self.0).pVtbl).Release)(self.0);
                self.0 = std::ptr::null_mut();
            }
        }
    }
}

// --------------------------------------------------------------------------
// GPU input conversion / ring buffers (DX11 NV12 VideoProcessor & BGRA ring)
// --------------------------------------------------------------------------

#[cfg(windows)]
pub(crate) struct D3dNv12Ring {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    venum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    slots: crate::gpu_sync::SlotSet,
    sync: crate::gpu_sync::GpuEvent,
    in_size: (u32, u32),
    out_size: (u32, u32),
    in_views: Vec<(*mut c_void, ID3D11VideoProcessorInputView)>,
}

#[cfg(windows)]
impl D3dNv12Ring {
    pub(crate) fn new(
        device: &ID3D11Device,
        in_size: (u32, u32),
        out_size: (u32, u32),
        fps: u32,
    ) -> Result<Self> {
        // VCN 4 hardware aligns NV12 surfaces to 64x16 (e.g. 2800x1752 -> 2816x1760).
        // Pre-allocating aligned textures + SetCrop avoids an internal AMF staging copy.
        let tex_size = nv12_aligned(out_size.0, out_size.1);
        unsafe {
            let ctx = device
                .GetImmediateContext()
                .map_err(|e| d3d_err("GetImmediateContext", e))?;
            let vdev: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| d3d_err("ID3D11VideoDevice", e))?;
            let vctx: ID3D11VideoContext = ctx
                .cast()
                .map_err(|e| d3d_err("ID3D11VideoContext", e))?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: fps.max(1), Denominator: 1 },
                InputWidth: in_size.0,
                InputHeight: in_size.1,
                OutputFrameRate: DXGI_RATIONAL { Numerator: fps.max(1), Denominator: 1 },
                OutputWidth: tex_size.0,
                OutputHeight: tex_size.1,
                // Unscaled (the normal case): plain conversion. Scaled: use the better filter,
                // OPTIMAL_SPEED is bilinear-class and makes text soft/aliased.
                Usage: if in_size == out_size {
                    D3D11_VIDEO_USAGE_OPTIMAL_SPEED
                } else {
                    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY
                },
            };
            let venum = vdev
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(|e| d3d_err("CreateVideoProcessorEnumerator", e))?;
            let vp = vdev
                .CreateVideoProcessor(&venum, 0)
                .map_err(|e| d3d_err("CreateVideoProcessor", e))?;

            // Input: full-range RGB (0..255). Output: BT.709 limited range (16..235).
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &in_cs);
            vctx.VideoProcessorSetOutputColorSpace(&vp, &out_cs);
            // Disable all auto-processing, filters, stereo, rotation, and blending so CSC blit
            // uses minimal fixed-function bandwidth and ~0% 3D shader EU time.
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            for filter in [
                D3D11_VIDEO_PROCESSOR_FILTER_BRIGHTNESS,
                D3D11_VIDEO_PROCESSOR_FILTER_CONTRAST,
                D3D11_VIDEO_PROCESSOR_FILTER_HUE,
                D3D11_VIDEO_PROCESSOR_FILTER_SATURATION,
                D3D11_VIDEO_PROCESSOR_FILTER_NOISE_REDUCTION,
                D3D11_VIDEO_PROCESSOR_FILTER_EDGE_ENHANCEMENT,
                D3D11_VIDEO_PROCESSOR_FILTER_ANAMORPHIC_SCALING,
                D3D11_VIDEO_PROCESSOR_FILTER_STEREO_ADJUSTMENT,
            ] {
                vctx.VideoProcessorSetStreamFilter(&vp, 0, filter, false, 0);
            }
            vctx.VideoProcessorSetStreamStereoFormat(
                &vp,
                0,
                false,
                D3D11_VIDEO_PROCESSOR_STEREO_FORMAT_MONO,
                false,
                false,
                D3D11_VIDEO_PROCESSOR_STEREO_FLIP_NONE,
                0,
            );
            vctx.VideoProcessorSetStreamRotation(&vp, 0, false, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY);
            vctx.VideoProcessorSetStreamAlpha(&vp, 0, false, 1.0);
            vctx.VideoProcessorSetOutputAlphaFillMode(&vp, D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE, 0);
            vctx.VideoProcessorSetOutputConstriction(&vp, false, SIZE::default());
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: in_size.0 as i32,
                bottom: in_size.1 as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: out_size.0 as i32,
                bottom: out_size.1 as i32,
            };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));
            vctx.VideoProcessorSetStreamFrameFormat(
                &vp,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );

            let mut ring = Vec::with_capacity(RING_LEN);
            let mut with_srv = true;
            for _ in 0..RING_LEN {
                let mut td = D3D11_TEXTURE2D_DESC {
                    Width: tex_size.0,
                    Height: tex_size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                if with_srv {
                    if let Err(e) = device.CreateTexture2D(&td, None, Some(&mut tex)) {
                        log(
                            crate::control::Level::Warn,
                            &format!(
                                "amf: NV12 texture with RENDER_TARGET|SHADER_RESOURCE failed ({e}); using RENDER_TARGET only"
                            ),
                        );
                        with_srv = false;
                        tex = None;
                    }
                }
                if !with_srv {
                    td.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                    device
                        .CreateTexture2D(&td, None, Some(&mut tex))
                        .map_err(|e| d3d_err("NV12 CreateTexture2D", e))?;
                }
                let tex = tex.ok_or_else(|| HostError::Encoder("amf: NV12 texture null".into()))?;
                let vd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut view = None;
                vdev.CreateVideoProcessorOutputView(&tex, &venum, &vd, Some(&mut view))
                    .map_err(|e| d3d_err("CreateVideoProcessorOutputView", e))?;
                let view =
                    view.ok_or_else(|| HostError::Encoder("amf: VP output view null".into()))?;
                ring.push((tex, view));
            }

            Ok(Self {
                vdev,
                vctx,
                venum,
                vp,
                ring,
                slots: crate::gpu_sync::SlotSet::new(RING_LEN),
                sync: crate::gpu_sync::GpuEvent::new(device),
                in_size,
                out_size,
                in_views: Vec::with_capacity(4),
            })
        }
    }

    /// Converts `src` into the next free ring slot. Returns the NV12 texture, the lease that keeps its
    /// slot reserved (hold it until the encoder is done with the texture) and the milliseconds spent
    /// waiting for the GPU to finish the conversion (0 while `RV_GPU_SYNC` is off, the default).
    pub(crate) fn convert(&mut self, src: &ID3D11Texture2D) -> Result<(ID3D11Texture2D, crate::gpu_sync::Lease, f64)> {
        self.convert_inner(src, true)
    }

    /// Like `convert`, for the transient DXGI Desktop Duplication surface: the input view is NOT
    /// cached and is dropped right after the blit, so no COM reference to the duplication texture
    /// survives until the caller's `ReleaseFrame()` (DXGI contract).
    pub(crate) fn convert_ephemeral(&mut self, src: &ID3D11Texture2D) -> Result<(ID3D11Texture2D, crate::gpu_sync::Lease, f64)> {
        self.convert_inner(src, false)
    }

    fn convert_inner(&mut self, src: &ID3D11Texture2D, cache_view: bool) -> Result<(ID3D11Texture2D, crate::gpu_sync::Lease, f64)> {
        unsafe {
            let vd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let raw = src.as_raw();
            let cached = if cache_view { self.in_views.iter().position(|(p, _)| *p == raw) } else { None };
            let in_view: ID3D11VideoProcessorInputView = match cached {
                Some(i) => self.in_views[i].1.clone(),
                None => {
                    let mut view = None;
                    self.vdev
                        .CreateVideoProcessorInputView(src, &self.venum, &vd, Some(&mut view))
                        .map_err(|e| d3d_err("CreateVideoProcessorInputView", e))?;
                    let view =
                        view.ok_or_else(|| HostError::Encoder("amf: VP input view null".into()))?;
                    if cache_view {
                        if self.in_views.len() >= 4 {
                            self.in_views.remove(0);
                        }
                        self.in_views.push((raw, view.clone()));
                    }
                    view
                }
            };
            let (slot, lease) = self.slots.acquire();
            let (tex, out_view) = &self.ring[slot];

            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let res = self
                .vctx
                .VideoProcessorBlt(&self.vp, out_view, 0, std::slice::from_ref(&stream));
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
            res.map_err(|e| d3d_err("VideoProcessorBlt", e))?;

            // Submit AND (only with RV_GPU_SYNC=1; default off) wait for the VideoProcessor write to finish: the
            // duplication surface may then be released to DWM and AMF/VCN reads complete data.
            let waited_ms = self.sync.settle();
            Ok((tex.clone(), lease, waited_ms))
        }
    }
}

#[cfg(windows)]
struct D3dBgraRing {
    ctx: ID3D11DeviceContext,
    ring: Vec<ID3D11Texture2D>,
    slots: crate::gpu_sync::SlotSet,
    sync: crate::gpu_sync::GpuEvent,
    size: (u32, u32),
}

#[cfg(windows)]
impl D3dBgraRing {
    fn new(device: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        unsafe {
            let ctx = device
                .GetImmediateContext()
                .map_err(|e| d3d_err("GetImmediateContext", e))?;
            let td = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut ring = Vec::with_capacity(RING_LEN);
            for _ in 0..RING_LEN {
                let mut tex = None;
                device
                    .CreateTexture2D(&td, None, Some(&mut tex))
                    .map_err(|e| d3d_err("BGRA CreateTexture2D", e))?;
                ring.push(tex.ok_or_else(|| HostError::Encoder("amf: BGRA texture null".into()))?);
            }
            Ok(Self { ctx, ring, slots: crate::gpu_sync::SlotSet::new(RING_LEN), sync: crate::gpu_sync::GpuEvent::new(device), size })
        }
    }

    fn copy_from(&mut self, src: &ID3D11Texture2D) -> (ID3D11Texture2D, crate::gpu_sync::Lease) {
        unsafe {
            let (slot, lease) = self.slots.acquire();
            let dst = &self.ring[slot];
            self.ctx.CopyResource(dst, src);
            self.sync.settle();
            (dst.clone(), lease)
        }
    }
}

#[cfg(windows)]
fn is_8bit_sdr_bgra(tex: &ID3D11Texture2D) -> bool {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    matches!(
        desc.Format,
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    )
}

#[cfg(windows)]
const fn wide_ascii<const N: usize>(s: &[u8]) -> [u16; N] {
    assert!(s.len() + 1 == N);
    let mut out = [0u16; N];
    let mut i = 0;
    while i < s.len() {
        out[i] = s[i] as u16;
        i += 1;
    }
    out
}

#[cfg(windows)]
const HEVC_FORCE_PICTURE_TYPE_W: [u16; 21] = wide_ascii(b"HevcForcePictureType");
#[cfg(windows)]
const HEVC_INSERT_HEADER_W: [u16; 17] = wide_ascii(b"HevcInsertHeader");
#[cfg(windows)]
const AVC_FORCE_PICTURE_TYPE_W: [u16; 17] = wide_ascii(b"ForcePictureType");
#[cfg(windows)]
const AVC_INSERT_SPS_W: [u16; 10] = wide_ascii(b"InsertSPS");
#[cfg(windows)]
const AVC_INSERT_PPS_W: [u16; 10] = wide_ascii(b"InsertPPS");
#[cfg(windows)]
const HEVC_FRAME_RATE_W: [u16; 14] = wide_ascii(b"HevcFrameRate");
#[cfg(windows)]
const AVC_FRAME_RATE_W: [u16; 10] = wide_ascii(b"FrameRate");

/// NV12 input path: BGRA -> NV12 by `ID3D11VideoProcessor` (BT.709 limited). The conversion normally
/// runs in the capture (`capture_win`) straight from the duplication surface, so frames arrive
/// already NV12 and the local ring is only kept for fallback frames (CPU/BGRA copy path).
#[cfg(windows)]
struct Nv12Input {
    device: ID3D11Device,
    ring: Option<D3dNv12Ring>,
    out_size: (u32, u32),
    fps: u32,
    /// Consecutive frames that arrived already converted by the capture.
    pre_streak: u32,
    /// Cached NV12 surface for repeated static/heartbeat BGRA frames (`(frame_seq, tex, lease)`).
    cached_frame: Option<(u64, ID3D11Texture2D, crate::gpu_sync::Lease)>,
}

#[cfg(windows)]
impl Nv12Input {
    fn with_ring(device: &ID3D11Device, ring: D3dNv12Ring, fps: u32) -> Self {
        Self {
            device: device.clone(),
            out_size: ring.out_size,
            ring: Some(ring),
            fps,
            pre_streak: 0,
            cached_frame: None,
        }
    }

    fn passthrough_only(device: &ID3D11Device, out_size: (u32, u32), fps: u32) -> Self {
        Self {
            device: device.clone(),
            ring: None,
            out_size,
            fps,
            pre_streak: 0,
            cached_frame: None,
        }
    }

    fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        in_w: u32,
        in_h: u32,
        frame_seq: Option<u64>,
    ) -> Result<(ID3D11Texture2D, crate::gpu_sync::Lease, f64)> {
        self.pre_streak = 0;
        if let Some(seq) = frame_seq {
            if let Some((c_seq, c_tex, c_lease)) = &self.cached_frame {
                if *c_seq == seq {
                    return Ok((c_tex.clone(), c_lease.clone(), 0.0));
                }
            }
        }
        let stale = self.ring.as_ref().is_none_or(|r| r.in_size != (in_w, in_h));
        if stale {
            self.cached_frame = None;
            self.ring = Some(D3dNv12Ring::new(&self.device, (in_w, in_h), self.out_size, self.fps)?);
        }
        match self.ring.as_mut() {
            Some(r) => {
                let (t, l, waited) = r.convert(src)?;
                if let Some(seq) = frame_seq {
                    self.cached_frame = Some((seq, t.clone(), l.clone()));
                }
                Ok((t, l, waited))
            }
            None => Err(HostError::Encoder("amf: NV12 ring missing".into())),
        }
    }

    /// A frame the capture already converted: used as is. After a few such frames the local ring
    /// (4 x 7.4 MB of VRAM) is released; it is rebuilt on demand if a BGRA frame shows up again.
    fn note_preconverted(&mut self) {
        self.pre_streak = self.pre_streak.saturating_add(1);
        if self.pre_streak == 3 {
            self.cached_frame = None;
            if self.ring.take().is_some() {
                log(
                    crate::control::Level::Info,
                    "amf: frames are converted to NV12 in capture; local VideoProcessor ring released",
                );
            }
        }
    }
}

#[cfg(windows)]
enum InputPath {
    /// Direct BGRA from a texture detached from DXGI (fallback; AMF converts internally).
    BgraDirect { size: (u32, u32) },
    /// Fallback BGRA 4-slot ring if `CreateSurfaceFromDX11Native` rejects the capture texture directly.
    BgraRing(D3dBgraRing),
    /// NV12 (default): converted by the capture straight from the duplication surface, or here by
    /// `ID3D11VideoProcessor` for BGRA frames / scaling.
    Nv12(Nv12Input),
}

#[cfg(windows)]
impl InputPath {
    fn format_label(&self) -> &'static str {
        match self {
            InputPath::BgraDirect { .. } => "bgra-direct",
            InputPath::BgraRing(_) => "bgra-ring",
            InputPath::Nv12(_) => "nv12",
        }
    }

    fn needs_crop(&self) -> bool {
        match self {
            InputPath::Nv12(n) => nv12_aligned(n.out_size.0, n.out_size.1) != n.out_size,
            InputPath::BgraDirect { .. } | InputPath::BgraRing(_) => false,
        }
    }

    fn prepare(
        &mut self,
        src: &ID3D11Texture2D,
        in_w: u32,
        in_h: u32,
        preconverted: bool,
        frame_lease: Option<crate::gpu_sync::Lease>,
        frame_seq: Option<u64>,
    ) -> Result<(ID3D11Texture2D, Option<crate::gpu_sync::Lease>)> {
        match self {
            InputPath::BgraDirect { size } => {
                if preconverted {
                    return Err(HostError::Encoder("amf: NV12 frame given to the BGRA-direct path".into()));
                }
                if *size != (in_w, in_h) {
                    return Err(HostError::Encoder(format!(
                        "amf: BGRA-direct input size changed from {}x{} to {}x{}",
                        size.0, size.1, in_w, in_h
                    )));
                }
                Ok((src.clone(), frame_lease))
            }
            InputPath::BgraRing(bgra) => {
                if preconverted {
                    return Err(HostError::Encoder("amf: NV12 frame given to the BGRA-ring path".into()));
                }
                if bgra.size != (in_w, in_h) {
                    return Err(HostError::Encoder(format!(
                        "amf: BGRA input size changed from {}x{} to {}x{}",
                        bgra.size.0, bgra.size.1, in_w, in_h
                    )));
                }
                let (t, l) = bgra.copy_from(src);
                Ok((t, Some(l)))
            }
            InputPath::Nv12(n) => {
                if preconverted {
                    n.note_preconverted();
                    Ok((src.clone(), frame_lease))
                } else {
                    let (t, l, _) = n.convert(src, in_w, in_h, frame_seq)?;
                    Ok((t, Some(l)))
                }
            }
        }
    }
}

// --------------------------------------------------------------------------
// Native AMD AMF DX11 Hardware Encoder
// --------------------------------------------------------------------------

/// Native AMD AMF DX11 hardware video encoder (`amfrt64.dll`).
///
/// Field declaration order enforces strict teardown on drop:
/// 0. `drain` (stops and joins `rv-amf-drain` BEFORE `encoder` terminates)
/// 1. `encoder` (`AMFComponent::Terminate` + `Release`)
/// 2. `context` (`AMFContext::Terminate` + `Release`)
/// 3. `input` (D3D11 ring textures & video processor)
/// 4. `_device` (`ID3D11Device`)
#[cfg(windows)]
pub struct AmfEncoder {
    drain: Option<DrainWorker>,
    encoder: AmfComponentHandle,
    context: AmfContextHandle,
    input: InputPath,
    _device: ID3D11Device,
    codec: AmfCodec,
    cfg: EncoderConfig,
    runtime_version: String,
    frame_no: u64,
    next_pts_100ns: i64,
    next_submit_seq: u64,
    logged_sps: bool,
    cached_csd: Vec<u8>,
    drain_msgs: Vec<DrainMsg>,
    /// Frame rate the rate controller currently assumes (follows the delivered fps, see
    /// [`AmfEncoder::set_rate_control_fps`]); `cfg.fps` stays the nominal / PTS rate.
    rc_fps: u32,
    /// Set once a live `FrameRate` write was rejected: stop trying (needs a re-init to change).
    rc_fps_unsupported: bool,
    logged_preconverted: bool,
    /// Pipelined mode: submit without waiting; outputs are collected by `poll_outputs`.
    pipelined: bool,
    /// Max frames in flight in pipelined mode (see [`pipeline_depth`]).
    depth: usize,
    pending: std::collections::VecDeque<PendingFrame>,
    /// Synchronous mode: leases of the most recent submissions (see `encode_frame`).
    sync_hold: std::collections::VecDeque<Option<crate::gpu_sync::Lease>>,
    /// A forced IDR could not be submitted (encoder queue full): force it on the next frame.
    want_idr: bool,
    /// Active gradual intra refresh: (units per frame, full cycle in frames). `None` = not active.
    intra_refresh: Option<(i64, u32)>,
    /// The last submit was refused (queue full / encoder stalled): the engine must retry that frame.
    skipped: bool,
    /// Consecutive outputs that were forced as IDR but carried no IDR NAL (the re-force is capped).
    key_mismatch_streak: u32,
}

/// Intra-refresh settings the component accepted (see [`AmfEncoder::apply_intra_refresh`]).
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct IntraRefreshApplied {
    units_per_frame: i64,
    cycle_frames: u32,
}

#[cfg(windows)]
// SAFETY: `AmfEncoder` is owned exclusively by the single video thread (never shared
// concurrently across threads), its `ID3D11Device` has `SetMultithreadProtected(true)`
// enabled, and AMF objects are thread-safe to move between threads.
unsafe impl Send for AmfEncoder {}

#[cfg(windows)]
impl AmfEncoder {
    /// Initializes a native AMD AMF DX11 hardware encoder (`Hevc` or `H264`) sharing the
    /// D3D11 device from `sample`.
    ///
    /// Gradual intra refresh (error resilience, not a quality setting) is requested when
    /// [`crate::health::refresh_cycle_frames`] is non-zero; if the driver rejects it at configure or
    /// init time the encoder is rebuilt once without it (the caller then falls back to a periodic IDR).
    pub fn new(codec: AmfCodec, cfg: EncoderConfig, sample: &CapturedFrame) -> Result<Self> {
        let cycle = crate::health::refresh_cycle_frames();
        if cycle > 0 {
            match Self::new_inner(codec, cfg, sample, cycle) {
                Ok(e) => return Ok(e),
                Err(e) => log(
                    crate::control::Level::Warn,
                    &format!("amf: init with intra refresh failed ({e}); retrying without it"),
                ),
            }
        }
        Self::new_inner(codec, cfg, sample, 0)
    }

    fn new_inner(codec: AmfCodec, mut cfg: EncoderConfig, sample: &CapturedFrame, refresh_cycle: u32) -> Result<Self> {
        cfg.width &= !1;
        cfg.height &= !1;
        if cfg.width < 16 || cfg.height < 16 {
            return Err(HostError::Encoder("amf: encoder size must be >= 16x16".into()));
        }

        let lib = AmfLibrary::global().map_err(HostError::Encoder)?;
        let sample_tex = sample
            .texture()
            .ok_or_else(|| HostError::Encoder("amf: requires a D3D11 GPU frame".into()))?;

        let device: ID3D11Device = unsafe {
            sample_tex
                .GetDevice()
                .map_err(|e| d3d_err("ID3D11Texture2D::GetDevice", e))?
        };
        unsafe {
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
                if let Ok(adapter) = dxgi_dev.GetAdapter() {
                    if let Ok(desc) = adapter.GetDesc() {
                        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                        let name = String::from_utf16_lossy(&desc.Description[..len]);
                        if desc.VendorId != 0x1002 {
                            log(
                                crate::control::Level::Warn,
                                &format!(
                                    "amf: capture D3D11 adapter is '{name}' (vendor=0x{:04x}, device=0x{:04x}, not AMD 0x1002)",
                                    desc.VendorId, desc.DeviceId
                                ),
                            );
                        } else {
                            log(
                                crate::control::Level::Info,
                                &format!(
                                    "amf: matched AMD D3D11 adapter '{name}' (device=0x{:04x}) for {}x{}",
                                    desc.DeviceId, cfg.width, cfg.height
                                ),
                            );
                        }
                    }
                }
            }
        }

        let fps_nominal = cfg.fps.max(1);
        let context = AmfContextHandle::create(lib.factory())?;
        let mut init_res = context.init_dx11(device.as_raw(), AMF_DX11_1);
        if init_res != AMF_OK {
            log(
                crate::control::Level::Warn,
                &format!(
                    "amf: InitDX11(DX11_1) returned {} ({init_res}); retrying DX11_0",
                    result_name(init_res)
                ),
            );
            init_res = context.init_dx11(device.as_raw(), AMF_DX11_0);
        }
        if init_res != AMF_OK {
            return Err(amf_err("Context::InitDX11", init_res));
        }

        // Build and validate the GPU input surface path before initializing the encoder component.
        let (mut input, mut surface_fmt) = Self::setup_input_path(&context, &device, sample, codec, &cfg)?;

        let comp_id = match codec {
            AmfCodec::Hevc => AMF_COMPONENT_HEVC,
            AmfCodec::H264 => AMF_COMPONENT_AVC,
        };
        let mut encoder = AmfComponentHandle::create(lib.factory(), &context, comp_id)?;

        let mut intra_refresh = Self::configure_component(&encoder, codec, &cfg, surface_fmt, refresh_cycle)?;
        if let Err(init_err) = encoder.init(surface_fmt, cfg.width as i32, cfg.height as i32) {
            if surface_fmt == AMF_SURFACE_BGRA {
                log(
                    crate::control::Level::Warn,
                    &format!(
                        "amf: encoder.init(AMF_SURFACE_BGRA) rejected ({init_err}); falling back to NV12 VideoProcessor"
                    ),
                );
                drop(encoder);
                let nv12 = Self::setup_nv12_path(&context, &device, sample, &cfg)?;
                input = InputPath::Nv12(nv12);
                surface_fmt = AMF_SURFACE_NV12;
                encoder = AmfComponentHandle::create(lib.factory(), &context, comp_id)?;
                intra_refresh = Self::configure_component(&encoder, codec, &cfg, surface_fmt, refresh_cycle)?;
                encoder.init(surface_fmt, cfg.width as i32, cfg.height as i32)?;
            } else if surface_fmt == AMF_SURFACE_NV12 && sample.nv12_size().is_none() && in_size_matches(sample, &cfg) {
                // NV12 rejected by this runtime: last resort is the BGRA input (AMF converts itself).
                log(
                    crate::control::Level::Warn,
                    &format!("amf: encoder.init(AMF_SURFACE_NV12) rejected ({init_err}); trying BGRA input"),
                );
                drop(encoder);
                input = Self::setup_bgra_path(&context, &device, sample_tex, (cfg.width, cfg.height))?;
                surface_fmt = AMF_SURFACE_BGRA;
                encoder = AmfComponentHandle::create(lib.factory(), &context, comp_id)?;
                intra_refresh = Self::configure_component(&encoder, codec, &cfg, surface_fmt, refresh_cycle)?;
                encoder.init(surface_fmt, cfg.width as i32, cfg.height as i32)?;
            } else {
                return Err(init_err);
            }
        }

        let pipelined = pipeline_enabled();
        let depth = pipeline_depth();
        let drain = if pipelined && drain_thread_enabled() {
            match DrainWorker::spawn(encoder.as_ptr()) {
                Some(w) => Some(w),
                None => {
                    log(crate::control::Level::Warn, "amf: failed to spawn rv-amf-drain thread; falling back to legacy polling");
                    None
                }
            }
        } else {
            None
        };
        let mut enc = Self {
            drain,
            encoder,
            context,
            input,
            _device: device,
            codec,
            cfg,
            runtime_version: lib.version_string(),
            frame_no: 0,
            next_pts_100ns: 0,
            next_submit_seq: 1,
            logged_sps: false,
            cached_csd: Vec::new(),
            drain_msgs: Vec::with_capacity(8),
            rc_fps: fps_nominal,
            rc_fps_unsupported: false,
            logged_preconverted: false,
            pipelined,
            depth,
            pending: std::collections::VecDeque::new(),
            sync_hold: std::collections::VecDeque::new(),
            want_idr: false,
            intra_refresh: intra_refresh.map(|a| (a.units_per_frame, a.cycle_frames)),
            skipped: false,
            key_mismatch_streak: 0,
        };
        enc.refresh_extradata();
        log(
            crate::control::Level::Info,
            &format!("amf: initialized {} ({}, csd={}B)", codec.as_str(), enc.describe(), enc.cached_csd.len()),
        );
        let mode = if enc.pipelined && enc.drain.is_some() {
            format!("pipelined+drain (depth {}, QueryOutput timeout {DRAIN_QUERY_TIMEOUT_MS} ms)", enc.depth)
        } else if enc.pipelined {
            format!("pipelined (depth {}, QueryOutput timeout {PIPELINE_QUERY_TIMEOUT_MS} ms)", enc.depth)
        } else {
            format!("synchronous (QueryOutput timeout {QUERY_TIMEOUT_MS} ms)")
        };
        log(crate::control::Level::Info, &format!("amf: submit mode = {mode} (RV_AMF_DRAIN=0 legacy poll, RV_AMF_PIPELINE=0 sync, RV_AMF_PIPELINE_DEPTH=1..4)"));
        crate::bench::note("amf.pipeline", mode);
        enc.log_color_state(surface_fmt);
        Ok(enc)
    }

    /// NV12 path. `sample` is either a BGRA frame (validated by converting it once through the
    /// local VideoProcessor) or a frame the capture already converted (validated by wrapping its
    /// own texture; its size must equal the encode size).
    fn setup_nv12_path(
        context: &AmfContextHandle,
        device: &ID3D11Device,
        sample: &CapturedFrame,
        cfg: &EncoderConfig,
    ) -> Result<Nv12Input> {
        let sample_tex = sample
            .texture()
            .ok_or_else(|| HostError::Encoder("amf: requires a D3D11 GPU frame".into()))?;
        let out_size = (cfg.width, cfg.height);
        let in_size = (sample.width, sample.height);
        let need_crop = nv12_aligned(out_size.0, out_size.1) != out_size;
        if let Some(sz) = sample.nv12_size() {
            if sz != out_size {
                return Err(HostError::Encoder(format!(
                    "amf: pre-converted NV12 frame is {}x{} but the encoder wants {}x{}",
                    sz.0, sz.1, out_size.0, out_size.1
                )));
            }
            let test_surf = context.create_surface_from_dx11_native(sample_tex.as_raw())?;
            if need_crop {
                let _ = test_surf.set_crop(0, 0, cfg.width as i32, cfg.height as i32);
            }
            drop(test_surf);
            return Ok(Nv12Input::passthrough_only(device, out_size, cfg.fps));
        }
        let mut ring = D3dNv12Ring::new(device, in_size, out_size, cfg.fps)?;
        let (first, _first_lease, _) = ring.convert(sample_tex)?;
        let test_surf = context.create_surface_from_dx11_native(first.as_raw())?;
        if need_crop {
            let _ = test_surf.set_crop(0, 0, cfg.width as i32, cfg.height as i32);
        }
        drop(test_surf);
        Ok(Nv12Input::with_ring(device, ring, cfg.fps))
    }

    /// BGRA input (AMF converts RGB -> YUV itself): the capture texture directly, else a 4-slot
    /// copy ring. Same-size only.
    fn setup_bgra_path(
        context: &AmfContextHandle,
        device: &ID3D11Device,
        sample_tex: &ID3D11Texture2D,
        out_size: (u32, u32),
    ) -> Result<InputPath> {
        match context.create_surface_from_dx11_native(sample_tex.as_raw()) {
            Ok(test_surf) => {
                drop(test_surf);
                Ok(InputPath::BgraDirect { size: out_size })
            }
            Err(direct_err) => {
                log(
                    crate::control::Level::Warn,
                    &format!("amf: direct BGRA wrap failed ({direct_err}); trying BGRA ring"),
                );
                let mut bgra = D3dBgraRing::new(device, out_size)?;
                let (first, _first_lease) = bgra.copy_from(sample_tex);
                let test_surf = context.create_surface_from_dx11_native(first.as_raw())?;
                drop(test_surf);
                Ok(InputPath::BgraRing(bgra))
            }
        }
    }

    /// Picks the input path. Default is NV12 (conversion by `ID3D11VideoProcessor`, explicit
    /// BT.709 limited, done by the capture straight from the duplication surface): the explicit
    /// matrix/range removes any ambiguity about what AMF's internal RGB->YUV shader does, and the
    /// full-frame BGRA copy disappears. `RV_AMF_INPUT=bgra` forces the old BGRA-direct path.
    fn setup_input_path(
        context: &AmfContextHandle,
        device: &ID3D11Device,
        sample: &CapturedFrame,
        codec: AmfCodec,
        cfg: &EncoderConfig,
    ) -> Result<(InputPath, AMF_SURFACE_FORMAT)> {
        let sample_tex = sample
            .texture()
            .ok_or_else(|| HostError::Encoder("amf: requires a D3D11 GPU frame".into()))?;
        let out_size = (cfg.width, cfg.height);
        let in_size = (sample.width, sample.height);
        if sample.nv12_size().is_some() {
            let n = Self::setup_nv12_path(context, device, sample, cfg)?;
            return Ok((InputPath::Nv12(n), AMF_SURFACE_NV12));
        }
        let bgra_ok = in_size == out_size && is_8bit_sdr_bgra(sample_tex);
        // The in-app benchmark may force either path for an A/B phase (process-local, never saved).
        let force_bgra = crate::bench::amf_input_override()
            .unwrap_or_else(|| std::env::var("RV_AMF_INPUT").is_ok_and(|v| v.eq_ignore_ascii_case("bgra")));
        if force_bgra && bgra_ok && codec == AmfCodec::Hevc {
            match Self::setup_bgra_path(context, device, sample_tex, out_size) {
                Ok(p) => return Ok((p, AMF_SURFACE_BGRA)),
                Err(e) => log(crate::control::Level::Warn, &format!("amf: RV_AMF_INPUT=bgra failed ({e}); using NV12")),
            }
        }
        match Self::setup_nv12_path(context, device, sample, cfg) {
            Ok(n) => Ok((InputPath::Nv12(n), AMF_SURFACE_NV12)),
            Err(nv12_err) => {
                if !bgra_ok {
                    return Err(nv12_err);
                }
                log(
                    crate::control::Level::Warn,
                    &format!("amf: NV12 VideoProcessor path failed ({nv12_err}); trying BGRA fallback"),
                );
                let p = Self::setup_bgra_path(context, device, sample_tex, out_size)?;
                Ok((p, AMF_SURFACE_BGRA))
            }
        }
    }

    fn configure_component(
        encoder: &AmfComponentHandle,
        codec: AmfCodec,
        cfg: &EncoderConfig,
        surface_fmt: AMF_SURFACE_FORMAT,
        refresh_cycle: u32,
    ) -> Result<Option<IntraRefreshApplied>> {
        let fps = cfg.fps.max(1);
        let target_bps = (cfg.bitrate_bps as i64).max(100_000);
        let peak_bps = target_bps;
        let vbv_bits = vbv_buffer_bits(cfg.bitrate_bps, fps);
        let max_au_bits = max_au_size_bits(cfg.bitrate_bps, fps, cfg.reliable_link);
        let gop = gop_frames_for_fps(fps);
        let (w, h) = (cfg.width as i32, cfg.height as i32);

        let set_req = |name: &str, val: AMFVariantStruct| -> Result<()> {
            let res = encoder.set_property(name, val);
            if res != AMF_OK {
                return Err(amf_err(&format!("SetProperty({name})"), res));
            }
            Ok(())
        };
        let set_opt = |name: &str, val: AMFVariantStruct| {
            let res = encoder.set_property(name, val);
            if res != AMF_OK {
                log(
                    crate::control::Level::Warn,
                    &format!("amf: optional SetProperty({name}) returned {} ({res})", result_name(res)),
                );
            }
        };

        match codec {
            AmfCodec::Hevc => {
                // CRITICAL: HevcUsage MUST be set FIRST because AMF resets dependent presets on Usage change.
                if encoder.set_property(HEVC_USAGE, AMFVariantStruct::from_i64(HEVC_USAGE_ULTRA_LOW_LATENCY))
                    != AMF_OK
                {
                    log(
                        crate::control::Level::Warn,
                        "amf: HevcUsage ULTRA_LOW_LATENCY rejected; falling back to LOW_LATENCY",
                    );
                    set_req(HEVC_USAGE, AMFVariantStruct::from_i64(HEVC_USAGE_LOW_LATENCY))?;
                }
                set_opt(HEVC_LOW_LATENCY_MODE, AMFVariantStruct::from_bool(true));
                set_opt(HEVC_QUALITY_PRESET, AMFVariantStruct::from_i64(HEVC_QUALITY_PRESET_SPEED));
                let rc_method = if cfg.reliable_link {
                    HEVC_RC_PEAK_CONSTRAINED_VBR
                } else {
                    HEVC_RC_LATENCY_CONSTRAINED_VBR
                };
                let hevc_peak_bps = if cfg.reliable_link {
                    (target_bps * 5 / 4).min(200_000_000)
                } else {
                    peak_bps
                };
                if encoder.set_property(HEVC_RATE_CONTROL_METHOD, AMFVariantStruct::from_i64(rc_method))
                    != AMF_OK
                {
                    log(
                        crate::control::Level::Warn,
                        "amf: HEVC VBR rate control rejected; falling back to CBR",
                    );
                    set_req(HEVC_RATE_CONTROL_METHOD, AMFVariantStruct::from_i64(HEVC_RC_CBR))?;
                }
                set_req(HEVC_TARGET_BITRATE, AMFVariantStruct::from_i64(target_bps))?;
                set_opt(HEVC_PEAK_BITRATE, AMFVariantStruct::from_i64(hevc_peak_bps));
                set_opt(HEVC_VBV_BUFFER_SIZE, AMFVariantStruct::from_i64(vbv_bits));
                set_opt(HEVC_MAX_AU_SIZE, AMFVariantStruct::from_i64(max_au_bits));
                set_req(HEVC_FRAME_RATE, AMFVariantStruct::from_rate(fps, 1))?;
                set_opt(HEVC_FRAME_SIZE, AMFVariantStruct::from_size(w, h));
                set_opt(HEVC_PROFILE, AMFVariantStruct::from_i64(HEVC_PROFILE_MAIN));
                set_opt(
                    HEVC_HEADER_INSERTION_MODE,
                    AMFVariantStruct::from_i64(HEVC_HEADER_INSERTION_IDR_ALIGNED),
                );
                set_opt(HEVC_MAX_NUM_REFRAMES, AMFVariantStruct::from_i64(1));
                set_opt(HEVC_MAX_LTR_FRAMES, AMFVariantStruct::from_i64(0));
                set_opt(HEVC_GOP_SIZE, AMFVariantStruct::from_i64(gop));
                // 0 = no periodic IDR spikes; initial IDR + client PLI handle recovery cleanly.
                set_opt(HEVC_GOPS_PER_IDR, AMFVariantStruct::from_i64(0));
                set_opt(HEVC_FILLER_DATA_ENABLE, AMFVariantStruct::from_bool(false));
                set_opt("HevcRateControlSkipFrameEnable", AMFVariantStruct::from_bool(false));
                set_opt(HEVC_RATE_CONTROL_PREANALYSIS_ENABLE, AMFVariantStruct::from_bool(false));
                set_opt(HEVC_PRE_ANALYSIS_ENABLE, AMFVariantStruct::from_bool(false));
                set_opt(HEVC_HIGH_MOTION_QUALITY_BOOST_ENABLE, AMFVariantStruct::from_bool(false));
                set_opt(HEVC_ENABLE_VBAQ, AMFVariantStruct::from_bool(false));
                set_opt(HEVC_MIN_QP_I, AMFVariantStruct::from_i64(14));
                set_opt(HEVC_MAX_QP_I, AMFVariantStruct::from_i64(34));
                set_opt(HEVC_MIN_QP_P, AMFVariantStruct::from_i64(14));
                set_opt(HEVC_MAX_QP_P, AMFVariantStruct::from_i64(36));
                set_opt(HEVC_QUERY_TIMEOUT, AMFVariantStruct::from_i64(query_timeout_ms()));
            }
            AmfCodec::H264 => {
                // CRITICAL: Usage MUST be set FIRST because AMF resets dependent presets on Usage change.
                if encoder.set_property(AVC_USAGE, AMFVariantStruct::from_i64(AVC_USAGE_ULTRA_LOW_LATENCY))
                    != AMF_OK
                {
                    log(
                        crate::control::Level::Warn,
                        "amf: AVC Usage ULTRA_LOW_LATENCY rejected; falling back to LOW_LATENCY",
                    );
                    set_req(AVC_USAGE, AMFVariantStruct::from_i64(AVC_USAGE_LOW_LATENCY))?;
                }
                set_opt(AVC_LOW_LATENCY_MODE, AMFVariantStruct::from_bool(true));
                set_opt(AVC_QUALITY_PRESET, AMFVariantStruct::from_i64(AVC_QUALITY_PRESET_SPEED));
                set_req(AVC_RATE_CONTROL_METHOD, AMFVariantStruct::from_i64(AVC_RC_CBR))?;
                set_req(AVC_TARGET_BITRATE, AMFVariantStruct::from_i64(target_bps))?;
                set_opt(AVC_PEAK_BITRATE, AMFVariantStruct::from_i64(peak_bps));
                set_opt(AVC_VBV_BUFFER_SIZE, AMFVariantStruct::from_i64(vbv_bits));
                set_req(AVC_FRAME_RATE, AMFVariantStruct::from_rate(fps, 1))?;
                set_opt(AVC_FRAME_SIZE, AMFVariantStruct::from_size(w, h));
                set_opt(AVC_PROFILE, AMFVariantStruct::from_i64(AVC_PROFILE_HIGH));
                set_opt(AVC_MAX_CONSECUTIVE_BPICTURES, AMFVariantStruct::from_i64(0));
                set_opt(AVC_B_PICTURES_PATTERN, AMFVariantStruct::from_i64(0));
                set_opt(AVC_IDR_PERIOD, AMFVariantStruct::from_i64(gop));
                set_opt(AVC_FILLER_DATA_ENABLE, AMFVariantStruct::from_bool(false));
                set_opt("RateControlSkipFrameEnable", AMFVariantStruct::from_bool(false));
                // Upstream VideoEncoderVCE.h defines RateControlPreanalysisEnable as amf_int64 (0=disabled);
                // fall back to bool(false) if an older runtime expects bool.
                if encoder.set_property(
                    AVC_RATE_CONTROL_PREANALYSIS_ENABLE,
                    AMFVariantStruct::from_i64(AVC_PREENCODE_DISABLED),
                ) != AMF_OK
                {
                    set_opt(AVC_RATE_CONTROL_PREANALYSIS_ENABLE, AMFVariantStruct::from_bool(false));
                }
                set_opt(AVC_PRE_ANALYSIS_ENABLE, AMFVariantStruct::from_bool(false));
                set_opt(AVC_ENABLE_VBAQ, AMFVariantStruct::from_bool(false));
                set_opt(AVC_QUERY_TIMEOUT, AMFVariantStruct::from_i64(query_timeout_ms()));
                set_opt(AVC_ENGINE_TYPE, AMFVariantStruct::from_i64(AMF_MEMORY_DX11 as i64));
            }
        }

        // Colour signalling. Every input path produces BT.709 *limited-range* 4:2:0 (the
        // VideoProcessor output on the NV12 path; the explicit studio profile on the BGRA path) and
        // the VUI says exactly that, so the decoder's default (limited, BT.709 for HD) is right and
        // Android needs no range hint. Failures are logged, never swallowed.
        let bgra = surface_fmt == AMF_SURFACE_BGRA;
        match codec {
            AmfCodec::Hevc => {
                set_opt(HEVC_NOMINAL_RANGE, AMFVariantStruct::from_i64(HEVC_NOMINAL_RANGE_STUDIO));
                // RGB input is full range (0..255); NV12 input is already studio range.
                set_opt(HEVC_INPUT_FULL_RANGE_COLOR, AMFVariantStruct::from_bool(bgra));
                if bgra {
                    // Drives AMF's internal RGB->YUV converter only; unused for NV12 input.
                    set_opt(HEVC_INPUT_COLOR_PROFILE, AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709));
                    set_opt(HEVC_OUTPUT_COLOR_PROFILE, AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709));
                }
                set_opt(HEVC_OUT_PRIMARIES, AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709));
                set_opt(HEVC_OUT_TRANSFER_CHAR, AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709));
                set_opt(HEVC_OUT_MATRIX_COEFF, AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709));
            }
            AmfCodec::H264 => {
                set_opt(AVC_OUTPUT_FULL_RANGE_COLOR, AMFVariantStruct::from_bool(false));
                set_opt(AVC_INPUT_FULL_RANGE_COLOR, AMFVariantStruct::from_bool(bgra));
                if bgra {
                    set_opt(AVC_INPUT_COLOR_PROFILE, AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709));
                    set_opt(AVC_OUTPUT_COLOR_PROFILE, AMFVariantStruct::from_i64(AMF_COLOR_PROFILE_709));
                }
                set_opt(AVC_OUT_PRIMARIES, AMFVariantStruct::from_i64(AMF_COLOR_PRIMARIES_BT709));
                set_opt(AVC_OUT_TRANSFER_CHAR, AMFVariantStruct::from_i64(AMF_COLOR_TRANSFER_BT709));
                set_opt(AVC_OUT_MATRIX_COEFF, AMFVariantStruct::from_i64(AMF_COLOR_MATRIX_BT709));
            }
        }
        Ok(Self::apply_intra_refresh(encoder, codec, cfg, refresh_cycle))
    }

    /// Requests gradual intra refresh (a rolling band of intra-coded CTBs / MBs: every region is re-coded
    /// as intra once per `refresh_cycle` frames, so a stale or corrupted block heals within ~1 s without any
    /// signalling). Error-resilience setting only: profile, preset, usage and rate control are untouched.
    /// Never fails the encoder: a rejected / ignored property is logged and `None` is returned (the caller then
    /// relies on RequestIdr + the periodic-IDR fallback). A past commit saw `AMF_INVALID_ARG` for value 0 on
    /// this driver, so the read-back after the write decides whether it is really active.
    fn apply_intra_refresh(
        encoder: &AmfComponentHandle,
        codec: AmfCodec,
        cfg: &EncoderConfig,
        refresh_cycle: u32,
    ) -> Option<IntraRefreshApplied> {
        if refresh_cycle == 0 {
            crate::bench::note("amf.intra_refresh", "off");
            return None;
        }
        let (units, _) = intra_refresh_units(codec, cfg.width, cfg.height, refresh_cycle);
        let names: &[&str] = match codec {
            AmfCodec::Hevc => &[HEVC_INTRA_REFRESH_NUM_CTBS_PER_SLOT],
            AmfCodec::H264 => &[AVC_INTRA_REFRESH_NUM_MBS_PER_SLOT, AVC_INTRA_REFRESH_NUM_MBS_PER_SLOT_ALT],
        };
        for name in names {
            let res = encoder.set_property(name, AMFVariantStruct::from_i64(units));
            if res != AMF_OK {
                log(
                    crate::control::Level::Warn,
                    &format!("amf: intra refresh SetProperty({name}={units}) returned {} ({res})", result_name(res)),
                );
                continue;
            }
            let readback = encoder.get_i64(name);
            if readback == Some(0) {
                log(crate::control::Level::Warn, &format!("amf: {name} accepted but reads back 0: intra refresh not active"));
                continue;
            }
            let units = readback.filter(|v| *v > 0).unwrap_or(units);
            let total = intra_refresh_units(codec, cfg.width, cfg.height, 1).0 as u64;
            let cycle = total.div_ceil(units as u64).max(1) as u32;
            log(
                crate::control::Level::Info,
                &format!(
                    "amf: intra refresh ACTIVE: {name}={units} per frame, full refresh cycle ~{cycle} frames (requested {refresh_cycle}, readback {})",
                    readback.map_or("n/a".to_string(), |v| v.to_string())
                ),
            );
            crate::bench::note("amf.intra_refresh", format!("{name}={units}/frame cycle~{cycle}f"));
            return Some(IntraRefreshApplied { units_per_frame: units, cycle_frames: cycle });
        }
        log(
            crate::control::Level::Warn,
            "amf: intra refresh unavailable on this driver; RequestIdr + periodic-IDR fallback only",
        );
        crate::bench::note("amf.intra_refresh", "unavailable (driver rejected)");
        None
    }

    /// See [`super::VideoEncoder::take_skipped`].
    pub fn take_skipped(&mut self) -> bool {
        std::mem::take(&mut self.skipped)
    }

    /// Full intra-refresh cycle in frames when gradual intra refresh is active.
    pub fn intra_refresh_cycle(&self) -> Option<u32> {
        self.intra_refresh.map(|(_, c)| c)
    }

    /// Logs once what the component reports for the colour properties after `Init` (read back with
    /// `GetProperty`, not what we asked for) and the chosen range / matrix.
    fn log_color_state(&self, surface_fmt: AMF_SURFACE_FORMAT) {
        let (nominal, in_full, prim, trans, mat, in_prof, out_prof) = match self.codec {
            AmfCodec::Hevc => (
                HEVC_NOMINAL_RANGE,
                HEVC_INPUT_FULL_RANGE_COLOR,
                HEVC_OUT_PRIMARIES,
                HEVC_OUT_TRANSFER_CHAR,
                HEVC_OUT_MATRIX_COEFF,
                HEVC_INPUT_COLOR_PROFILE,
                HEVC_OUTPUT_COLOR_PROFILE,
            ),
            AmfCodec::H264 => (
                AVC_OUTPUT_FULL_RANGE_COLOR,
                AVC_INPUT_FULL_RANGE_COLOR,
                AVC_OUT_PRIMARIES,
                AVC_OUT_TRANSFER_CHAR,
                AVC_OUT_MATRIX_COEFF,
                AVC_INPUT_COLOR_PROFILE,
                AVC_OUTPUT_COLOR_PROFILE,
            ),
        };
        let g = |n: &str| self.encoder.get_i64(n).map_or_else(|| "?".to_string(), |v| v.to_string());
        let range = match self.encoder.get_i64(nominal) {
            Some(0) => "limited(16-235)",
            Some(_) => "FULL(0-255)",
            None => "unknown",
        };
        log(
            crate::control::Level::Info,
            &format!(
                "amf: color {} path={} range={range} matrix=BT.709 (requested; readback nominal={} in_full={} in_profile={} out_profile={} primaries={} transfer={} matrix={})",
                self.codec.as_str(),
                if surface_fmt == AMF_SURFACE_BGRA { "bgra(full RGB in)" } else { "nv12(limited, VideoProcessor)" },
                g(nominal),
                g(in_full),
                g(in_prof),
                g(out_prof),
                g(prim),
                g(trans),
                g(mat),
            ),
        );
        // Read-only diagnostics (nothing is changed): confirm what the runtime really applied.
        // "?" = property not exposed by this runtime. Level 6.2 (value 186) would hint that the
        // driver advertises a far higher level than needed (bigger DPB on the decoder).
        let (skip, level, tier) = match self.codec {
            AmfCodec::Hevc => ("HevcRateControlSkipFrameEnable", "HevcProfileLevel", "HevcTier"),
            AmfCodec::H264 => ("RateControlSkipFrameEnable", "ProfileLevel", ""),
        };
        let rcm = match self.codec {
            AmfCodec::Hevc => HEVC_RATE_CONTROL_METHOD,
            AmfCodec::H264 => AVC_RATE_CONTROL_METHOD,
        };
        crate::bench::note("amf.codec", self.codec.as_str());
        crate::bench::note("amf.input_path", if surface_fmt == AMF_SURFACE_BGRA { "bgra" } else { "nv12" });
        crate::bench::note("amf.range", range);
        crate::bench::note("amf.rc_method", g(rcm));
        crate::bench::note("amf.rc_skip_frame", g(skip));
        crate::bench::note("amf.profile_level", g(level));
        crate::bench::note("amf.tier", if tier.is_empty() { "-".to_string() } else { g(tier) });
        log(
            crate::control::Level::Info,
            &format!(
                "amf: applied {} rc_skip_frame={} profile_level={} tier={} (Level x10 e.g. 153=5.1 156=5.2 186=6.2)",
                self.codec.as_str(),
                g(skip),
                g(level),
                if tier.is_empty() { "-".to_string() } else { g(tier) },
            ),
        );
    }

    /// Polls `QueryOutput` up to `max_wait` when the driver returns `AMF_REPEAT`.
    ///
    /// `HevcQueryTimeout` makes most runtimes block *inside* `QueryOutput`, so a call that already
    /// took a while is simply repeated (no extra sleep, lowest latency). Only a runtime that
    /// returns immediately gets a short yield and then sub-millisecond sleeps: never a busy spin.
    fn drain_one_output_wait(&self, max_wait: std::time::Duration) -> Result<Option<Vec<u8>>> {
        let start = std::time::Instant::now();
        let mut spins = 0u32;
        loop {
            let call = std::time::Instant::now();
            let (res, maybe_data) = self.encoder.query_output();
            match (res, maybe_data) {
                (AMF_OK, Some(data)) => {
                    let buf = data.query_buffer()?;
                    return Ok(Some(buf.copy_bytes_with_headroom(256)));
                }
                (AMF_REPEAT, _) => {
                    if start.elapsed() >= max_wait {
                        return Ok(None);
                    }
                    if call.elapsed() >= std::time::Duration::from_micros(200) {
                        continue; // the driver already waited for us
                    }
                    spins += 1;
                    if spins <= 2 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_micros(300));
                    }
                }
                (AMF_EOF, _) | (AMF_OK, None) => return Ok(None),
                (other, _) => return Err(amf_err("Component::QueryOutput", other)),
            }
        }
    }

    fn refresh_extradata(&mut self) {
        let hevc = self.codec == AmfCodec::Hevc;
        let prop = if hevc { HEVC_EXTRADATA } else { AVC_EXTRADATA };
        if let Some(raw) = self.encoder.get_extradata_bytes(prop) {
            if let Some(csd) = super::extradata_to_annexb(hevc, &raw) {
                if self.cached_csd != csd {
                    self.cached_csd = csd;
                }
            }
        }
    }

    /// Logs the VUI colour description of the first emitted SPS and warns if it does not describe
    /// the BT.709 limited-range pixels this encoder produces.
    fn log_sps_vui(nal: &[u8]) {
        match parse_hevc_sps_vui(nal) {
            Some(v) => {
                let colour = v.colour.map_or_else(
                    || "colour_description absent".to_string(),
                    |(p, t, m)| format!("primaries={p} transfer={t} matrix={m}"),
                );
                let range = if !v.signal_type_present {
                    "video_signal_type absent (decoder default = limited)"
                } else if v.full_range {
                    "video_full_range=1 (FULL)"
                } else {
                    "video_full_range=0 (limited)"
                };
                let ok = !v.full_range && v.colour.is_none_or(|c| c == (1, 1, 1));
                if ok {
                    log(
                        crate::control::Level::Info,
                        &format!("amf: hevc VUI: {range}, {colour} (matches BT.709 limited pixels)"),
                    );
                } else {
                    log(
                        crate::control::Level::Warn,
                        &format!("amf: hevc VUI MISMATCH: {range}, {colour}; pixels are BT.709 limited (colours/contrast may look off)"),
                    );
                }
            }
            None => log(crate::control::Level::Info, "amf: hevc VUI not parsed (unsupported SPS layout); cannot verify range/matrix"),
        }
    }

    /// Wraps the frame's NV12/BGRA texture into an AMF surface with PTS/duration and, when asked,
    /// the forced-IDR properties.
    fn make_surface(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<(AmfSurfaceHandle, Option<crate::gpu_sync::Lease>)> {
        let src_tex = frame
            .texture()
            .ok_or_else(|| HostError::Encoder("amf: frame has no D3D11 texture".into()))?;

        let pre = frame.nv12_size();
        if let Some(sz) = pre {
            if sz != (self.cfg.width, self.cfg.height) {
                return Err(HostError::Encoder(format!(
                    "amf: pre-converted NV12 frame is {}x{}, encoder is {}x{}",
                    sz.0, sz.1, self.cfg.width, self.cfg.height
                )));
            }
            if !self.logged_preconverted {
                self.logged_preconverted = true;
                log(
                    crate::control::Level::Info,
                    "amf: input = NV12 converted in capture straight from the duplication surface (no full-frame BGRA copy)",
                );
            }
        }
        let (ring_tex, lease) = self
            .input
            .prepare(src_tex, frame.width, frame.height, pre.is_some(), frame.lease(), frame.frame_seq())?;
        let surface = self.context.create_surface_from_dx11_native(ring_tex.as_raw())?;
        if self.input.needs_crop() {
            let _ = surface.set_crop(0, 0, self.cfg.width as i32, self.cfg.height as i32);
        }

        let fps = self.cfg.fps.max(1) as i64;
        let pts_100ns = self.next_pts_100ns as amf_pts;
        let dur_100ns = (10_000_000 / fps) as amf_pts;
        self.next_pts_100ns = self.next_pts_100ns.saturating_add(dur_100ns);
        surface.set_pts(pts_100ns);
        surface.set_duration(dur_100ns);

        if force_idr || self.frame_no == 0 {
            let (r1, r2, r3) = match self.codec {
                AmfCodec::Hevc => (
                    surface.set_property_w(&HEVC_FORCE_PICTURE_TYPE_W, AMFVariantStruct::from_i64(HEVC_PICTURE_TYPE_IDR)),
                    surface.set_property_w(&HEVC_INSERT_HEADER_W, AMFVariantStruct::from_bool(true)),
                    AMF_OK,
                ),
                AmfCodec::H264 => (
                    surface.set_property_w(&AVC_FORCE_PICTURE_TYPE_W, AMFVariantStruct::from_i64(AVC_PICTURE_TYPE_IDR)),
                    surface.set_property_w(&AVC_INSERT_SPS_W, AMFVariantStruct::from_bool(true)),
                    surface.set_property_w(&AVC_INSERT_PPS_W, AMFVariantStruct::from_bool(true)),
                ),
            };
            if r1 != AMF_OK || r2 != AMF_OK || r3 != AMF_OK {
                log(
                    crate::control::Level::Warn,
                    &format!("amf: forcing IDR on the surface was rejected ({r1}, {r2}, {r3})"),
                );
            }
        }

        Ok((surface, lease))
    }

    /// Remembers the SPS/VUI of the first emitted HEVC access unit in the log.
    fn log_first_sps(&mut self, bytes: &[u8]) {
        if !self.logged_sps && self.codec == AmfCodec::Hevc {
            if let Some(nal) = find_hevc_sps_nal(bytes) {
                self.logged_sps = true;
                if let Some(hex) = extract_hevc_sps_hex(bytes) {
                    log(crate::control::Level::Info, &format!("amf: hevc-sps={hex}"));
                }
                Self::log_sps_vui(nal);
            }
        }
    }

    /// Frames submitted whose output has not been delivered yet (0 in synchronous mode).
    pub fn pending_count(&self) -> usize {
        if let Some(d) = &self.drain {
            d.uncollected_len()
        } else {
            self.pending.len()
        }
    }

    /// True when the dedicated background drain thread (`rv-amf-drain`) is active.
    pub fn has_drain_thread(&self) -> bool {
        self.drain.is_some()
    }

    /// Frames still queued inside VCN (not yet returned by `QueryOutput`).
    fn vcn_in_flight(&self) -> usize {
        if let Some(d) = &self.drain {
            d.pending_len()
        } else {
            self.pending.len()
        }
    }

    /// Pipelined `encode`: submits `frame` (AMF queues it behind the one still encoding) and
    /// returns without waiting for its output. Finished outputs are collected by `poll_outputs`.
    /// Synchronous mode wraps the classic submit-then-wait path.
    pub fn encode_frame_units(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<super::EncodedUnit>> {
        if !self.pipelined {
            let submitted = std::time::Instant::now();
            let data = self.encode_frame(frame, force_idr)?;
            return Ok(if data.is_empty() {
                Vec::new()
            } else {
                let key = super::annexb_is_key(self.codec == AmfCodec::Hevc, &data).unwrap_or(false);
                vec![super::EncodedUnit { data, key, submitted, done: std::time::Instant::now() }]
            });
        }
        let mut out = Vec::new();
        // When the dedicated drain thread is active, pop any outputs already finished before checking backpressure.
        if self.drain.is_some() {
            self.collect_drain_outputs(&mut out, std::time::Duration::ZERO)?;
        }
        let force = force_idr || self.want_idr;
        // Back-pressure: never hold more than `self.depth` frames (bounds latency and keeps the
        // input ring from being overwritten while the VCN still reads it).
        let bench = crate::bench::active();
        let t_bp = std::time::Instant::now();
        if self.vcn_in_flight() >= self.depth {
            let wait = std::time::Duration::from_millis(if self.frame_no <= 3 { 100 } else { 25 });
            self.collect_outputs(&mut out, wait)?;
            if bench {
                crate::bench::on_stage(crate::bench::Stage::Backpressure, t_bp.elapsed().as_secs_f64() * 1000.0);
            }
            if self.vcn_in_flight() >= self.depth {
                // Encoder stalled: skip this source frame (the next one carries newer content). The engine is told
                // to retry it: if the screen goes static right after, nothing newer would ever arrive.
                self.want_idr = force;
                self.skipped = true;
                crate::health::on_encoder_skipped();
                return Ok(out);
            }
        } else if bench {
            crate::bench::on_stage(crate::bench::Stage::Backpressure, 0.0);
        }
        let key = force || self.frame_no == 0;
        let (surface, lease) = self.make_surface(frame, force)?;
        let submitted = std::time::Instant::now();
        let seq = self.next_submit_seq;
        self.next_submit_seq = self.next_submit_seq.wrapping_add(1).max(1);
        // Push before `SubmitInput` when `DrainWorker` is active so the background drain thread
        // never sees a finished output before its `PendingFrame` exists in `d.pending`.
        let mut lease = lease;
        if let Some(d) = &self.drain {
            d.push_pending(PendingFrame { seq, key, submitted, _lease: lease.take() });
        }
        let mut submit_res = self.encoder.submit_input(surface.as_data_ptr());
        if submit_res == AMF_INPUT_FULL {
            let cancelled = self.drain.as_ref().and_then(|d| d.cancel_pending(seq));
            // Input queue full: read one output to make room, then retry once.
            self.collect_outputs(&mut out, std::time::Duration::from_millis(10))?;
            if let Some(d) = &self.drain {
                d.push_pending(cancelled.unwrap_or(PendingFrame {
                    seq,
                    key,
                    submitted,
                    _lease: None,
                }));
            }
            submit_res = self.encoder.submit_input(surface.as_data_ptr());
        }
        // Release our wrapper ref immediately; AMF retains its own ref until HW encode completes.
        drop(surface);
        if bench {
            crate::bench::on_stage(crate::bench::Stage::Submit, submitted.elapsed().as_secs_f64() * 1000.0);
        }
        match submit_res {
            AMF_OK | AMF_NEED_MORE_INPUT => {
                self.want_idr = false;
                self.frame_no += 1;
                if self.drain.is_none() {
                    self.pending.push_back(PendingFrame { seq, key, submitted, _lease: lease });
                }
            }
            AMF_INPUT_FULL => {
                if let Some(d) = &self.drain {
                    d.cancel_pending(seq);
                }
                self.want_idr = key;
                self.skipped = true;
                crate::health::on_encoder_skipped();
            }
            other => {
                if let Some(d) = &self.drain {
                    d.cancel_pending(seq);
                }
                return Err(amf_err("Component::SubmitInput", other));
            }
        }
        if self.drain.is_some() {
            self.collect_drain_outputs(&mut out, std::time::Duration::ZERO)?;
        }
        Ok(out)
    }

    /// Reads finished outputs, waiting up to `max_wait` for the first one and then draining
    /// whatever is already done. A stalled encoder (nothing for 2 s) is reported as an error so the
    /// caller rebuilds it.
    pub fn poll_outputs(&mut self, max_wait: std::time::Duration) -> Result<Vec<super::EncodedUnit>> {
        let mut out = Vec::new();
        self.collect_outputs(&mut out, max_wait)?;
        Ok(out)
    }

    /// The key flag the client will see: strictly derived from Annex-B VCL NALs in `data`,
    /// never trusting `requested` for P-slices or non-VCL packets. If a forced IDR did not
    /// produce an IRAP/IDR slice, re-arms `want_idr` up to 3 times in a row.
    fn resolve_key(&mut self, requested: bool, data: &[u8]) -> bool {
        let hevc = self.codec == AmfCodec::Hevc;
        let real = super::annexb_is_key(hevc, data);
        if real == Some(true) {
            self.key_mismatch_streak = 0;
            return true;
        }
        if !requested {
            return false;
        }
        crate::health::on_key_mismatch();
        self.key_mismatch_streak += 1;
        if self.key_mismatch_streak <= 3 {
            log(
                crate::control::Level::Warn,
                &format!("amf: IDR was forced but the output has no IDR NAL (streak {}); forcing again on the next frame", self.key_mismatch_streak),
            );
            self.want_idr = true;
        }
        false
    }

    fn finalize_output(&mut self, data: &mut Vec<u8>, requested_key: bool) -> bool {
        self.log_first_sps(data);
        if self.cached_csd.is_empty() {
            self.refresh_extradata();
        }
        let hevc = self.codec == AmfCodec::Hevc;
        let key = self.resolve_key(requested_key, data);
        if key {
            super::ensure_inband_csd(hevc, data, &mut self.cached_csd);
        } else {
            super::learn_csd_from_annexb(hevc, data, &mut self.cached_csd);
        }
        key
    }

    fn collect_drain_outputs(&mut self, out: &mut Vec<super::EncodedUnit>, max_wait: std::time::Duration) -> Result<()> {
        let mut msgs = std::mem::take(&mut self.drain_msgs);
        msgs.clear();
        if let Some(d) = &self.drain {
            while let Ok(m) = d.rx.try_recv() {
                msgs.push(m);
            }
            if msgs.is_empty() && !max_wait.is_zero() && d.uncollected_len() > 0 {
                match d.rx.recv_timeout(max_wait) {
                    Ok(m) => {
                        msgs.push(m);
                        while let Ok(m) = d.rx.try_recv() {
                            msgs.push(m);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        self.drain_msgs = msgs;
                        return Err(HostError::Encoder("amf: drain thread exited unexpectedly".into()));
                    }
                }
            }
        }
        let mut drain_err = None;
        for m in msgs.drain(..) {
            match m {
                DrainMsg::Output { mut data, key, submitted, vcn_done } => {
                    if let Some(d) = &self.drain {
                        d.note_collected();
                    }
                    let key = self.finalize_output(&mut data, key);
                    out.push(super::EncodedUnit { data, key, submitted, done: vcn_done });
                }
                DrainMsg::Error(e) => {
                    drain_err = Some(e);
                    break;
                }
            }
        }
        self.drain_msgs = msgs;
        if let Some(e) = drain_err {
            return Err(HostError::Encoder(e));
        }
        if out.is_empty() {
            if let Some(d) = &self.drain {
                if d.oldest_pending_elapsed().is_some_and(|e| e > std::time::Duration::from_secs(2)) {
                    d.clear_pending();
                    return Err(HostError::Encoder("amf: no output for 2 s with frames in flight".into()));
                }
            }
        }
        Ok(())
    }

    fn collect_outputs(&mut self, out: &mut Vec<super::EncodedUnit>, max_wait: std::time::Duration) -> Result<()> {
        if self.drain.is_some() {
            return self.collect_drain_outputs(out, max_wait);
        }
        let mut wait = max_wait;
        while !self.pending.is_empty() {
            match self.drain_one_output_wait(wait)? {
                Some(mut bytes) => {
                    if let Some(p) = self.pending.pop_front() {
                        let key = self.finalize_output(&mut bytes, p.key);
                        out.push(super::EncodedUnit { data: bytes, key, submitted: p.submitted, done: std::time::Instant::now() });
                    }
                    wait = std::time::Duration::ZERO;
                }
                None => break,
            }
        }
        if out.is_empty() {
            if let Some(p) = self.pending.front() {
                if p.submitted.elapsed() > std::time::Duration::from_secs(2) {
                    self.pending.clear();
                    return Err(HostError::Encoder("amf: no output for 2 s with frames in flight".into()));
                }
            }
        }
        Ok(())
    }

    /// Encodes one GPU frame into an Annex-B HEVC or H.264 bitstream.
    pub fn encode_frame(&mut self, frame: &CapturedFrame, force_idr: bool) -> Result<Vec<u8>> {
        let force = force_idr || self.want_idr || self.frame_no == 0;
        let (surface, lease) = self.make_surface(frame, force)?;
        // Synchronous mode: a QueryOutput timeout can return before the VCN is done with the input;
        // keep the last few submissions' slots reserved so they are not rewritten under it.
        self.sync_hold.push_back(lease);
        while self.sync_hold.len() > 3 {
            self.sync_hold.pop_front();
        }
        let mut drained: Option<Vec<u8>> = None;
        let mut submit_res = self.encoder.submit_input(surface.as_data_ptr());
        if submit_res == AMF_INPUT_FULL {
            drained = self.drain_one_output_wait(std::time::Duration::from_millis(10))?;
            submit_res = self.encoder.submit_input(surface.as_data_ptr());
        }
        // Release our wrapper ref immediately; AMF retains its own ref until HW encode completes.
        drop(surface);

        match submit_res {
            AMF_OK | AMF_NEED_MORE_INPUT => {
                self.want_idr = false;
                self.frame_no += 1;
            }
            AMF_INPUT_FULL => {
                // Transient backpressure: return whatever we drained (if any) without failing the encoder.
                self.want_idr = force;
                self.skipped = true;
                crate::health::on_encoder_skipped();
                return Ok(if force {
                    Vec::new()
                } else if let Some(mut bytes) = drained {
                    let _ = self.finalize_output(&mut bytes, false);
                    bytes
                } else {
                    Vec::new()
                });
            }
            other => return Err(amf_err("Component::SubmitInput", other)),
        }

        let wait = if self.frame_no <= 3 {
            std::time::Duration::from_millis(100)
        } else {
            std::time::Duration::from_millis(25)
        };
        match self.drain_one_output_wait(wait)? {
            Some(mut bytes) => {
                let _ = self.finalize_output(&mut bytes, force);
                Ok(bytes)
            }
            None => Ok(if force {
                Vec::new()
            } else if let Some(mut bytes) = drained {
                let _ = self.finalize_output(&mut bytes, false);
                bytes
            } else {
                Vec::new()
            }),
        }
    }

    /// Dynamically updates target/peak bitrate and VBV buffer size without recreating the encoder.
    pub fn set_bitrate_live(&mut self, bps: u32) -> Result<bool> {
        let target_bps = (bps as i64).max(100_000);
        let rc_fps = self.rc_fps.max(1);
        let vbv_bits = vbv_buffer_bits(bps, rc_fps);
        let (k_target, k_peak, k_vbv) = match self.codec {
            AmfCodec::Hevc => (HEVC_TARGET_BITRATE, HEVC_PEAK_BITRATE, HEVC_VBV_BUFFER_SIZE),
            AmfCodec::H264 => (AVC_TARGET_BITRATE, AVC_PEAK_BITRATE, AVC_VBV_BUFFER_SIZE),
        };
        let r_target = self
            .encoder
            .set_property(k_target, AMFVariantStruct::from_i64(target_bps));
        let peak_bps = if self.codec == AmfCodec::Hevc && self.cfg.reliable_link {
            (target_bps * 5 / 4).min(200_000_000)
        } else {
            target_bps
        };
        let r_peak = self.encoder.set_property(k_peak, AMFVariantStruct::from_i64(peak_bps));
        let r_vbv = self.encoder.set_property(k_vbv, AMFVariantStruct::from_i64(vbv_bits));
        let mut r_au = AMF_OK;
        if self.codec == AmfCodec::Hevc {
            let max_au = max_au_size_bits(bps, rc_fps, self.cfg.reliable_link);
            r_au = self
                .encoder
                .set_property(HEVC_MAX_AU_SIZE, AMFVariantStruct::from_i64(max_au));
        }
        if r_peak != AMF_OK || r_vbv != AMF_OK || r_au != AMF_OK {
            log(
                crate::control::Level::Warn,
                &format!("amf: live bitrate: peak={r_peak} vbv={r_vbv} max_au={r_au} (target={r_target})"),
            );
        }

        if r_target == AMF_OK {
            self.cfg.bitrate_bps = bps;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Tells the rate controller the frame rate content is really delivered at, so each frame
    /// gets `bitrate / delivered_fps` bits instead of `bitrate / configured_fps` (a 60 fps game on
    /// a 120 fps stream otherwise only ever uses half its budget per frame). Only the
    /// `FrameRate` property is written: no re-init, no IDR. `Ok(false)` = not applied (the caller
    /// keeps the previous value; after one rejection no further writes are attempted).
    pub fn set_rate_control_fps(&mut self, fps: u32) -> Result<bool> {
        let fps = fps.clamp(1, self.cfg.fps.max(1));
        if fps == self.rc_fps {
            return Ok(true);
        }
        if self.rc_fps_unsupported {
            return Ok(false);
        }
        let key_w: &[u16] = match self.codec {
            AmfCodec::Hevc => &HEVC_FRAME_RATE_W,
            AmfCodec::H264 => &AVC_FRAME_RATE_W,
        };
        let r = self.encoder.set_property_w(key_w, AMFVariantStruct::from_rate(fps, 1));
        if r != AMF_OK {
            self.rc_fps_unsupported = true;
            log(
                crate::control::Level::Warn,
                &format!("amf: live FrameRate update rejected ({}, {r}); rate control keeps {} fps", result_name(r), self.rc_fps),
            );
            return Ok(false);
        }
        let old = self.rc_fps;
        self.rc_fps = fps;
        if self.codec == AmfCodec::Hevc {
            let max_au = max_au_size_bits(self.cfg.bitrate_bps, fps, self.cfg.reliable_link);
            let r = self.encoder.set_property(HEVC_MAX_AU_SIZE, AMFVariantStruct::from_i64(max_au));
            if r != AMF_OK {
                crate::logfile::write_line("debug", &format!("amf: MaxAUSize update with FrameRate failed ({r})"));
            }
        }
        crate::logfile::write_line("debug", &format!("amf: rate-control frame rate {old} -> {fps} fps (target {} fps)", self.cfg.fps));
        Ok(true)
    }

    /// Updates nominal FPS and target bitrate in-place without rebuilding AMF.
    pub fn update_rate(&mut self, fps: u32, bitrate_bps: u32) -> bool {
        let fps = fps.clamp(1, 240);
        if fps != self.cfg.fps {
            if self.rc_fps_unsupported {
                return false;
            }
            let key_w: &[u16] = match self.codec {
                AmfCodec::Hevc => &HEVC_FRAME_RATE_W,
                AmfCodec::H264 => &AVC_FRAME_RATE_W,
            };
            let r = self.encoder.set_property_w(key_w, AMFVariantStruct::from_rate(fps, 1));
            if r != AMF_OK {
                self.rc_fps_unsupported = true;
                log(
                    crate::control::Level::Warn,
                    &format!("amf: live FrameRate update ({} -> {fps}) rejected ({}, {r})", self.cfg.fps, result_name(r)),
                );
                return false;
            }
            self.cfg.fps = fps;
            self.rc_fps = fps;
        }
        matches!(self.set_bitrate_live(bitrate_bps), Ok(true))
    }

    pub fn encoded_size(&self) -> (u32, u32) {
        (self.cfg.width, self.cfg.height)
    }

    /// `Some(encode size)` when frames can (and should) be handed over already converted to NV12
    /// by the capture; `None` when this encoder needs BGRA frames.
    pub fn nv12_capture_size(&self) -> Option<(u32, u32)> {
        matches!(self.input, InputPath::Nv12(_)).then_some((self.cfg.width, self.cfg.height))
    }

    /// Human-readable encoder summary for logs and diagnostics.
    pub fn describe(&self) -> String {
        let rc = match (self.codec, self.cfg.reliable_link) {
            (AmfCodec::Hevc, true) => "pc-vbr",
            (AmfCodec::Hevc, false) => "lc-vbr",
            (AmfCodec::H264, _) => "cbr",
        };
        format!(
            "amfrt64.dll {}, dx11 {}, {rc}, {}x{}@{} {} kbps",
            self.runtime_version,
            self.input.format_label(),
            self.cfg.width,
            self.cfg.height,
            self.cfg.fps,
            self.cfg.bitrate_bps / 1000,
        )
    }

    pub fn codec(&self) -> AmfCodec {
        self.codec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intra_refresh_units_cover_the_picture_in_the_requested_cycle() {
        // 2800x1752 HEVC: 44 x 28 = 1232 CTBs; 120 frames -> 11 CTBs/frame -> 112-frame real cycle.
        assert_eq!(intra_refresh_units(AmfCodec::Hevc, 2800, 1752, 120), (11, 112));
        // H.264 1920x1080: 120 x 68 = 8160 MBs; 120 frames -> 68/frame.
        assert_eq!(intra_refresh_units(AmfCodec::H264, 1920, 1080, 120), (68, 120));
        // never zero, never a cycle longer than requested
        let (per, cycle) = intra_refresh_units(AmfCodec::Hevc, 64, 64, 1200);
        assert_eq!((per, cycle), (1, 1));
        for c in [8u32, 30, 60, 120, 600, 1200] {
            let (per, real) = intra_refresh_units(AmfCodec::Hevc, 2800, 1752, c);
            assert!(per >= 1 && real <= c, "cycle {c}: per {per} real {real}");
        }
    }

    #[test]
    fn pipeline_depth_parsing() {
        assert_eq!(parse_pipeline_depth(None), 2);
        assert_eq!(parse_pipeline_depth(Some("3")), 3);
        assert_eq!(parse_pipeline_depth(Some(" 4 ")), 4);
        assert_eq!(parse_pipeline_depth(Some("1")), 1);
        for bad in ["0", "5", "-1", "x", ""] {
            assert_eq!(parse_pipeline_depth(Some(bad)), 2, "{bad}");
        }
    }

    #[test]
    fn vbv_and_gop_helpers_stay_bounded() {
        assert_eq!(vbv_buffer_bits(14_000_000, 120), 3_500_000);
        assert_eq!(vbv_buffer_bits(1_000_000, 60), 512_000);
        // 60 Mbps @120 fps = 500 kbit/frame: 6x on USB, 4x on LAN; floor 400 kbit.
        assert_eq!(max_au_size_bits(60_000_000, 120, true), 3_000_000);
        assert_eq!(max_au_size_bits(60_000_000, 120, false), 2_000_000);
        assert_eq!(max_au_size_bits(1_000_000, 120, true), 400_000);
        assert_eq!(max_au_size_bits(1_000_000, 120, false), 400_000);
        assert_eq!(gop_frames_for_fps(60), 600);
        assert_eq!(gop_frames_for_fps(120), 1200);
        assert_eq!(gop_frames_for_fps(240), 1200);
        assert_eq!(AmfCodec::Hevc.as_str(), "hevc");
        assert_eq!(AmfCodec::H264.as_str(), "h264");
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn sps_vui_parser_reads_range_and_matrix() {
        // x265 SPS (640x360, 8-bit, 1 RPS): BT.709 limited / BT.709 full / BT.601-ish full.
        let limited709 = "4201010408000003009e0800000300003f9000a0402d2cb2549265780b501010104000000300400000030142";
        let full709 = "4201010408000003009e0800000300003f9000a0402d2cb2549265780b701010104000000300400000030142";
        let full601 = "4201010408000003009e0800000300003f9000a0402d2cb2549265780b705060604000000300400000030142";
        let v = parse_hevc_sps_vui(&unhex(limited709)).unwrap();
        assert!(v.vui_present && v.signal_type_present && !v.full_range);
        assert_eq!(v.colour, Some((1, 1, 1)));
        let v = parse_hevc_sps_vui(&unhex(full709)).unwrap();
        assert!(v.full_range);
        assert_eq!(v.colour, Some((1, 1, 1)));
        let v = parse_hevc_sps_vui(&unhex(full601)).unwrap();
        assert!(v.full_range);
        assert_eq!(v.colour, Some((5, 6, 6)));
        // truncated / garbage never panics
        assert_eq!(parse_hevc_sps_vui(&unhex("4201")), None);
        assert_eq!(parse_hevc_sps_vui(&unhex("42010101")), None);
    }

    #[test]
    fn rate_control_fps_follows_delivery_within_bounds() {
        assert_eq!(rate_control_fps_for(120.0, 120), 120);
        assert_eq!(rate_control_fps_for(61.0, 120), 65);
        assert_eq!(rate_control_fps_for(60.0, 120), 60);
        assert_eq!(rate_control_fps_for(10.0, 120), MIN_RC_FPS);
        assert_eq!(rate_control_fps_for(500.0, 120), 120);
        assert_eq!(rate_control_fps_for(0.0, 20), 20); // never above the target, even below the floor
        assert_eq!(rate_control_fps_for(f64::NAN, 60), MIN_RC_FPS);
    }

    #[test]
    fn nv12_alignment_matches_vcn() {
        assert_eq!(nv12_aligned(2800, 1752), (2816, 1760));
        assert_eq!(nv12_aligned(1920, 1080), (1920, 1088));
        assert_eq!(nv12_aligned(64, 16), (64, 16));
    }

    #[test]
    fn drain_enabled_parses_env_values() {
        assert!(parse_drain_enabled(None));
        assert!(parse_drain_enabled(Some("")));
        assert!(parse_drain_enabled(Some("1")));
        assert!(parse_drain_enabled(Some("on")));
        assert!(!parse_drain_enabled(Some("0")));
        assert!(!parse_drain_enabled(Some("off")));
        assert!(!parse_drain_enabled(Some("OFF")));
        assert!(!parse_drain_enabled(Some("false")));
        assert!(!parse_drain_enabled(Some("no")));
        assert!(!parse_drain_enabled(Some("old")));
        assert!(!parse_drain_enabled(Some(" old ")));
    }

    #[test]
    fn extract_hevc_sps_hex_finds_nal_type_33() {
        // VPS (type 32: 0x40 0x01) + SPS (type 33: 0x42 0x01 0xaa 0xbb) + PPS (type 34: 0x44 0x01)
        let stream = [
            0, 0, 0, 1, 0x40, 0x01, 0x11,
            0, 0, 0, 1, 0x42, 0x01, 0xaa, 0xbb,
            0, 0, 1, 0x44, 0x01, 0x22,
        ];
        assert_eq!(extract_hevc_sps_hex(&stream).as_deref(), Some("4201aabb"));
        assert_eq!(extract_hevc_sps_hex(&[0, 0, 0, 1, 0x40, 0x01]), None);
    }
}
