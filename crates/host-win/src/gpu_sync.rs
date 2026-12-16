//! GPU ordering, texture-slot ownership and tear checks for the capture -> encoder hand-off.
//!
//! Why this exists (bug `2026-12-06-tearing-gpu-hazards`): the capture converts the DXGI duplication
//! surface into a ring of NV12 textures with `VideoProcessorBlt` and hands the texture to AMF, which
//! (pipelined, depth 2..4) keeps reading it from the VCN engine for several milliseconds. Before this
//! module nothing guaranteed that
//!
//! 1. the VideoProcessor write had *finished* (only `Flush`, which submits but does not wait) when the
//!    duplication surface was released to DWM and when AMF started to read, and
//! 2. a ring slot was not overwritten by a later `VideoProcessorBlt` while AMF (or the engine's retained
//!    `last_frame`) still referenced it (the BGRA copy path had only two slots).
//!
//! Both produce frames that are part one moment, part another = horizontal tears.
//!
//! * [`sync_enabled`]: `RV_GPU_SYNC` (default **off**; `1|on|true|yes` enables) + benchmark A/B override.
//!   On: an `ID3D11Query(EVENT)` is issued after every capture-side GPU write and waited for (bounded)
//!   before the duplication surface is released / the texture goes to AMF.
//!   Default off since the 2026-12-06 benchmark: the wait cost capture+convert ~0.8 -> ~3.8 ms, own 3D
//!   load 0.5 -> 4.3 %, scroll 1 % low 71 -> 36 fps and late frames 0.4 -> 3.4 %, while the tear test found
//!   0 torn frames without it. The slot leases (below) stay on: they cost nothing and cover the AMF-reads
//!   -a-slot-while-it-is-rewritten hazard.
//! * [`SlotSet`] / [`Lease`]: per-slot in-flight tracking. A slot is only rewritten when no frame, no
//!   retained `last_frame` and no pending AMF submission holds a [`Lease`] on it.
//! * [`Yuv`] / [`is_torn`] / [`TearProbe`]: host-side tear test used by the benchmark `tear` phase.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ toggle

/// 0 = no override, 1 = force on, 2 = force off (benchmark A/B).
static SYNC_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// Pure parse of `RV_GPU_SYNC`: unset / anything but an explicit "on" word = disabled.
pub fn parse_sync(v: Option<&str>) -> bool {
    matches!(v.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("1" | "on" | "true" | "yes"))
}

/// GPU completion waits on the capture side (default off, `RV_GPU_SYNC=1` enables).
pub fn sync_enabled() -> bool {
    match SYNC_OVERRIDE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => parse_sync(std::env::var("RV_GPU_SYNC").ok().as_deref()),
    }
}

/// Benchmark A/B: `Some(on)` forces the sync on/off for a phase, `None` = env / default.
pub fn set_sync_override(v: Option<bool>) {
    SYNC_OVERRIDE.store(match v { Some(true) => 1, Some(false) => 2, None => 0 }, Ordering::SeqCst);
}

pub fn sync_override() -> Option<bool> {
    match SYNC_OVERRIDE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

// ------------------------------------------------------------------ counters

static WAITS: AtomicU64 = AtomicU64::new(0);
static WAIT_US: AtomicU64 = AtomicU64::new(0);
static WAIT_MAX_US: AtomicU64 = AtomicU64::new(0);
static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static SLOT_WAITS: AtomicU64 = AtomicU64::new(0);
static SLOT_OVERRUNS: AtomicU64 = AtomicU64::new(0);

/// Snapshot of the process-wide counters (cumulative since start; the bench report takes deltas).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// GPU event waits done (one per converted / copied frame while the sync is on).
    pub waits: u64,
    pub wait_us_total: u64,
    pub wait_us_max: u64,
    /// Waits that hit the timeout (GPU stalled > [`WAIT_TIMEOUT`]): the frame was passed on anyway.
    pub timeouts: u64,
    /// Times capture had to wait for a free texture slot (encoder / retained frame still held them all).
    pub slot_waits: u64,
    /// Times no slot became free in time and the oldest was rewritten anyway (a tear was possible).
    pub slot_overruns: u64,
}

pub fn counters() -> Counters {
    Counters {
        waits: WAITS.load(Ordering::Relaxed),
        wait_us_total: WAIT_US.load(Ordering::Relaxed),
        wait_us_max: WAIT_MAX_US.load(Ordering::Relaxed),
        timeouts: TIMEOUTS.load(Ordering::Relaxed),
        slot_waits: SLOT_WAITS.load(Ordering::Relaxed),
        slot_overruns: SLOT_OVERRUNS.load(Ordering::Relaxed),
    }
}

/// Longest the capture thread waits for the GPU to finish one conversion before giving up.
pub const WAIT_TIMEOUT: Duration = Duration::from_millis(20);
/// Longest capture waits for a free texture slot before rewriting the oldest one.
pub const SLOT_WAIT: Duration = Duration::from_millis(4);

#[cfg(windows)]
fn note_wait(us: u64, timed_out: bool) {
    WAITS.fetch_add(1, Ordering::Relaxed);
    WAIT_US.fetch_add(us, Ordering::Relaxed);
    WAIT_MAX_US.fetch_max(us, Ordering::Relaxed);
    if timed_out {
        TIMEOUTS.fetch_add(1, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------------ slot ownership

/// Proof that somebody (a frame, the engine's retained frame, a pending AMF submission) still uses a
/// texture slot. The slot is free again when every clone of its lease is dropped.
pub struct Lease(Arc<AtomicU32>);

impl Lease {
    fn new(c: &Arc<AtomicU32>) -> Self {
        c.fetch_add(1, Ordering::AcqRel);
        Self(c.clone())
    }
}

impl Clone for Lease {
    fn clone(&self) -> Self {
        Self::new(&self.0)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Round-robin slot bookkeeping for a texture ring: hands out the next *free* slot.
pub struct SlotSet {
    users: Vec<Arc<AtomicU32>>,
    next: usize,
}

impl SlotSet {
    pub fn new(len: usize) -> Self {
        Self { users: (0..len.max(1)).map(|_| Arc::new(AtomicU32::new(0))).collect(), next: 0 }
    }

    pub fn len(&self) -> usize {
        self.users.len()
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }

    fn free_from_next(&self) -> Option<usize> {
        let n = self.users.len();
        (0..n).map(|i| (self.next + i) % n).find(|&i| self.users[i].load(Ordering::Acquire) == 0)
    }

    /// Slots currently held by someone.
    pub fn busy(&self) -> usize {
        self.users.iter().filter(|u| u.load(Ordering::Acquire) != 0).count()
    }

    /// Picks the next free slot and leases it. When every slot is held, waits up to [`SLOT_WAIT`] for
    /// one to be released; if none is, the oldest (`next`) is reused anyway (counted as an overrun: the
    /// encoder may still read it) so a static screen can never freeze waiting for a slot.
    pub fn acquire(&mut self) -> (usize, Lease) {
        let idx = match self.free_from_next() {
            Some(i) => i,
            None => {
                SLOT_WAITS.fetch_add(1, Ordering::Relaxed);
                let t0 = Instant::now();
                loop {
                    if let Some(i) = self.free_from_next() {
                        break i;
                    }
                    if t0.elapsed() >= SLOT_WAIT {
                        SLOT_OVERRUNS.fetch_add(1, Ordering::Relaxed);
                        break self.next;
                    }
                    std::thread::sleep(Duration::from_micros(250));
                }
            }
        };
        self.next = (idx + 1) % self.users.len();
        (idx, Lease::new(&self.users[idx]))
    }
}

// ------------------------------------------------------------------ tear classification (pure)

/// One sampled pixel of an NV12 frame (BT.709 limited).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Yuv(pub u8, pub u8, pub u8);

/// Two samples are "the same colour" when every component is within `tol`.
pub fn same_color(a: Yuv, b: Yuv, tol: u8) -> bool {
    a.0.abs_diff(b.0) <= tol && a.1.abs_diff(b.1) <= tol && a.2.abs_diff(b.2) <= tol
}

/// Tolerance of the uniformity test (encode-free NV12 straight from the VideoProcessor; a scaled
/// conversion can differ by a couple of levels between rows).
pub const TEAR_TOL: u8 = 6;

/// A tear-test frame is a single flat colour: it is torn when any two sampled points differ.
pub fn is_torn(samples: &[Yuv]) -> bool {
    match samples.split_first() {
        Some((first, rest)) => rest.iter().any(|s| !same_color(*first, *s, TEAR_TOL)),
        None => false,
    }
}

/// Sample positions for a `w x h` frame: 3 rows (top band, middle, bottom band) x 4 columns that avoid
/// the centred frame-counter text of the test pattern. Even coordinates (chroma is 2x2 subsampled).
pub fn sample_points(w: u32, h: u32) -> Vec<(u32, u32)> {
    let ys = [8.min(h.saturating_sub(2)), (h / 2) & !1, h.saturating_sub(10)];
    let xs = [w / 10, w / 4, w * 3 / 4, w * 9 / 10];
    let mut v = Vec::with_capacity(12);
    for &y in &ys {
        for &x in &xs {
            v.push((x & !1, y & !1));
        }
    }
    v
}

// ------------------------------------------------------------------ Windows: GPU event + tear probe

#[cfg(windows)]
pub use win::{GpuEvent, TearProbe};

#[cfg(windows)]
mod win {
    use super::*;
    use windows::core::BOOL;
    use windows::Win32::Foundation::S_FALSE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    /// `ID3D11Query(EVENT)` on the immediate context: "everything submitted so far has finished".
    pub struct GpuEvent {
        ctx: Option<ID3D11DeviceContext>,
        query: Option<ID3D11Query>,
        logged_timeout: bool,
    }

    impl GpuEvent {
        pub fn new(device: &ID3D11Device) -> Self {
            let ctx = match unsafe { device.GetImmediateContext() } {
                Ok(c) => Some(c),
                Err(e) => {
                    crate::control::log(
                        crate::control::Level::Warn,
                        &format!("gpu-sync: GetImmediateContext failed ({e}); sync disabled"),
                    );
                    None
                }
            };
            let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            let mut q = None;
            let query = if ctx.is_some() {
                match unsafe { device.CreateQuery(&desc, Some(&mut q)) } {
                    Ok(()) => q,
                    Err(e) => {
                        crate::control::log(
                            crate::control::Level::Warn,
                            &format!("gpu-sync: ID3D11Query(EVENT) unavailable ({e}); falling back to Flush only"),
                        );
                        None
                    }
                }
            } else {
                None
            };
            Self { ctx, query, logged_timeout: false }
        }

        /// Submits everything queued (`Flush`) and, when [`sync_enabled`], waits until the GPU has
        /// executed it (bounded by [`WAIT_TIMEOUT`]). Returns the wait in milliseconds (0 = not waited).
        pub fn settle(&mut self) -> f64 {
            let Some(ctx) = self.ctx.as_ref() else {
                return 0.0;
            };
            unsafe {
                let Some(q) = self.query.as_ref().filter(|_| sync_enabled()) else {
                    ctx.Flush();
                    return 0.0;
                };
                ctx.End(q);
                ctx.Flush();
                let t0 = Instant::now();
                let mut yields = 0u32;
                let flags = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
                loop {
                    let mut done = BOOL(0);
                    match ctx.GetData(
                        q,
                        Some(&mut done as *mut BOOL as *mut _),
                        std::mem::size_of::<BOOL>() as u32,
                        flags,
                    ) {
                        Ok(()) if done.as_bool() => {
                            let us = t0.elapsed().as_micros() as u64;
                            note_wait(us, false);
                            return us as f64 / 1000.0;
                        }
                        Ok(()) => {}
                        Err(e) if e.code() == S_FALSE => {}
                        Err(_) => {
                            let us = t0.elapsed().as_micros() as u64;
                            note_wait(us, false);
                            return us as f64 / 1000.0;
                        }
                    }
                    if t0.elapsed() >= WAIT_TIMEOUT {
                        let us = t0.elapsed().as_micros() as u64;
                        note_wait(us, true);
                        if !self.logged_timeout {
                            self.logged_timeout = true;
                            crate::control::log(
                                crate::control::Level::Warn,
                                &format!("gpu-sync: GPU did not finish the capture conversion within {} ms; passing the frame on (logged once)", WAIT_TIMEOUT.as_millis()),
                            );
                        }
                        return us as f64 / 1000.0;
                    }
                    yields += 1;
                    if yields == 1 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_micros(250));
                    }
                }
            }
        }
    }

    /// Reads a few pixels of a converted NV12 frame (staging copy) and tests for uniformity.
    pub struct TearProbe {
        device: ID3D11Device,
        ctx: Option<ID3D11DeviceContext>,
        staging: Option<(ID3D11Texture2D, (u32, u32))>,
        failed: bool,
    }

    impl TearProbe {
        pub fn new(device: &ID3D11Device) -> Self {
            let (ctx, failed) = match unsafe { device.GetImmediateContext() } {
                Ok(c) => (Some(c), false),
                Err(_) => (None, true),
            };
            Self { device: device.clone(), ctx, staging: None, failed }
        }

        /// `visible` = the encode size (the texture may be larger: 64x16 aligned). `None` when the
        /// readback is unsupported on this driver (logged once).
        pub fn sample(&mut self, nv12: &ID3D11Texture2D, visible: (u32, u32)) -> Option<Vec<Yuv>> {
            if self.failed {
                return None;
            }
            let ctx = self.ctx.as_ref()?;
            unsafe {
                let mut td = D3D11_TEXTURE2D_DESC::default();
                nv12.GetDesc(&mut td);
                let size = (td.Width, td.Height);
                if self.staging.as_ref().is_none_or(|(_, s)| *s != size) {
                    let sd = D3D11_TEXTURE2D_DESC {
                        Width: size.0,
                        Height: size.1,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut t = None;
                    if let Err(e) = self.device.CreateTexture2D(&sd, None, Some(&mut t)) {
                        self.failed = true;
                        crate::control::log(crate::control::Level::Warn, &format!("tear-test: NV12 staging texture unavailable ({e}); host tear check disabled"));
                        return None;
                    }
                    self.staging = t.map(|t| (t, size));
                }
                let st = &self.staging.as_ref()?.0;
                ctx.CopyResource(st, nv12);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                if let Err(e) = ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m)) {
                    self.failed = true;
                    crate::control::log(crate::control::Level::Warn, &format!("tear-test: Map of the NV12 staging texture failed ({e}); host tear check disabled"));
                    return None;
                }
                let pitch = m.RowPitch as usize;
                let base = m.pData as *const u8;
                let uv_base = base.add(pitch * size.1 as usize);
                let mut out = Vec::with_capacity(12);
                for (x, y) in sample_points(visible.0, visible.1) {
                    let (x, y) = (x as usize, y as usize);
                    let luma = *base.add(y * pitch + x);
                    let uv = uv_base.add((y / 2) * pitch + (x & !1));
                    out.push(Yuv(luma, *uv, *uv.add(1)));
                }
                ctx.Unmap(st, 0);
                Some(out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_env_parsing() {
        assert!(!parse_sync(None), "default is off (see module docs)");
        assert!(!parse_sync(Some("")));
        for on in ["1", "on", "ON", " true ", "yes"] {
            assert!(parse_sync(Some(on)), "{on}");
        }
        for off in ["0", "off", "OFF", " false ", "no", "maybe"] {
            assert!(!parse_sync(Some(off)), "{off}");
        }
    }

    #[test]
    fn slots_are_not_reused_while_leased() {
        let mut s = SlotSet::new(3);
        let (a, la) = s.acquire();
        let (b, _lb) = s.acquire();
        let (c, _lc) = s.acquire();
        assert_eq!((a, b, c), (0, 1, 2));
        assert_eq!(s.busy(), 3);
        drop(la);
        // slot 0 is the only free one even though round-robin would point at 0 anyway
        let (d, ld) = s.acquire();
        assert_eq!(d, 0);
        let lclone = ld.clone();
        drop(ld);
        assert_eq!(s.busy(), 3, "a clone keeps the slot busy");
        drop(lclone);
        assert_eq!(s.busy(), 2);
    }

    #[test]
    fn free_slot_is_skipped_to_in_round_robin() {
        let mut s = SlotSet::new(4);
        let (_, l0) = s.acquire(); // slot 0 held
        let (_, l1) = s.acquire();
        drop(l1); // slot 1 free again
        let (_, _l2) = s.acquire(); // 2
        let (_, _l3) = s.acquire(); // 3
        let (i, _l) = s.acquire(); // 0 busy -> must skip to 1
        assert_eq!(i, 1);
        drop(l0);
    }

    #[test]
    fn exhausted_ring_overruns_after_waiting() {
        let mut s = SlotSet::new(2);
        let (_, _a) = s.acquire();
        let (_, _b) = s.acquire();
        let before = counters().slot_overruns;
        let t = Instant::now();
        let (i, _c) = s.acquire();
        assert_eq!(i, 0, "oldest slot is reused");
        assert!(t.elapsed() >= SLOT_WAIT);
        assert!(counters().slot_overruns > before);
    }

    #[test]
    fn tear_classification() {
        let red = Yuv(63, 102, 240);
        let green = Yuv(173, 42, 26);
        assert!(!is_torn(&[red, red, Yuv(65, 100, 238)]));
        assert!(is_torn(&[red, red, green]));
        assert!(is_torn(&[green, red, red]));
        assert!(!is_torn(&[]));
    }

    #[test]
    fn sample_points_are_even_and_inside() {
        for (w, h) in [(2800u32, 1752u32), (1920, 1080), (640, 360)] {
            let p = sample_points(w, h);
            assert_eq!(p.len(), 12);
            for (x, y) in p {
                assert!(x % 2 == 0 && y % 2 == 0 && x < w && y < h, "{x},{y} in {w}x{h}");
            }
        }
    }
}
