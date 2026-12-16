//! DXGI Desktop Duplication (Windows 8+).

use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;

use crate::capture::{pick_output_index_opts, CapturedFrame, FrameData, OutputInfo};
use crate::encode::amf::D3dNv12Ring;
use crate::{HostError, Rect, Result};

static NEXT_DEVICE_ID: AtomicU64 = AtomicU64::new(1);
/// Textures in the BGRA copy ring (>= pipeline depth 4 + retained frame + being written + spare).
const COPY_RING: usize = 8;

fn from_rect(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn wstr(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Display-config view of one active target: which GDI source it feeds, its
/// monitor name and connector technology.
struct TargetInfo {
    gdi_name: String,
    friendly: String,
    tech: i32,
}

fn display_targets() -> Vec<TargetInfo> {
    let mut out = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).0 != 0 {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).0 != 0 {
            return out;
        }
        paths.truncate(np as usize);
        for p in &paths {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt.header.adapterId = p.targetInfo.adapterId;
            tgt.header.id = p.targetInfo.id;
            let (friendly, tech) = if DisplayConfigGetDeviceInfo(&mut tgt.header) == 0 {
                (wstr(&tgt.monitorFriendlyDeviceName), tgt.outputTechnology.0)
            } else {
                (String::new(), p.targetInfo.outputTechnology.0)
            };
            out.push(TargetInfo { gdi_name: wstr(&src.viewGdiDeviceName), friendly, tech });
        }
    }
    out
}

/// `EnumDisplayDevices`: (GDI name, adapter string, is primary).
fn gdi_devices() -> Vec<(String, String, bool)> {
    let mut v = Vec::new();
    unsafe {
        let mut i = 0;
        loop {
            let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            if !EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0).as_bool() {
                break;
            }
            v.push((wstr(&dd.DeviceName), wstr(&dd.DeviceString), dd.StateFlags.0 & DISPLAY_DEVICE_PRIMARY_DEVICE.0 != 0));
            i += 1;
        }
    }
    v
}

/// One GPU adapter, for the startup log.
#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_mb: u64,
    pub software: bool,
}

pub fn list_adapters() -> Vec<AdapterInfo> {
    let mut v = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return v };
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            if let Ok(d) = a.GetDesc1() {
                v.push(AdapterInfo {
                    name: wstr(&d.Description),
                    vendor_id: d.VendorId,
                    device_id: d.DeviceId,
                    dedicated_mb: (d.DedicatedVideoMemory as u64) >> 20,
                    software: d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
                });
            }
            i += 1;
        }
    }
    v
}

/// One enumerated output with the COM objects needed to duplicate it.
struct Found {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    info: OutputInfo,
}

/// Fresh enumeration of every adapter and every output. Ordinals are only
/// valid for this snapshot (adapters/outputs come and go: spacedesk, IddCx,
/// hybrid GPUs), so nothing here may be cached across re-inits.
fn enumerate_all() -> Result<Vec<Found>> {
    let mut v = Vec::new();
    let targets = display_targets();
    let gdi = gdi_devices();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let adapter_name = adapter.GetDesc1().map(|d| wstr(&d.Description)).unwrap_or_default();
            let mut oi = 0;
            while let Ok(out) = adapter.EnumOutputs(oi) {
                if let Ok(d) = out.GetDesc() {
                    let name = wstr(&d.DeviceName);
                    let target = targets.iter().find(|t| t.gdi_name.eq_ignore_ascii_case(&name));
                    let g = gdi.iter().find(|g| g.0.eq_ignore_ascii_case(&name));
                    let info = OutputInfo {
                        adapter_index: ai,
                        output_index: oi,
                        adapter_name: adapter_name.clone(),
                        desktop_rect: from_rect(d.DesktopCoordinates),
                        attached: d.AttachedToDesktop.as_bool(),
                        friendly_name: target.map(|t| t.friendly.clone()).unwrap_or_default(),
                        device_string: g.map(|g| g.1.clone()).unwrap_or_default(),
                        primary: g.is_some_and(|g| g.2),
                        technology: target.map(|t| t.tech),
                        name,
                    };
                    v.push(Found { adapter: adapter.clone(), output: out, info });
                }
                oi += 1;
            }
            ai += 1;
        }
    }
    Ok(v)
}

pub fn list_outputs() -> Result<Vec<OutputInfo>> {
    Ok(enumerate_all()?.into_iter().map(|f| f.info).collect())
}

/// GPU-side frame: a texture we own, so the duplication frame can be released immediately. Either
/// a BGRA copy of the duplication surface (`nv12 == None`) or, when the encoder asked for it, the
/// NV12 (BT.709 limited) conversion of the duplication surface (`nv12 == Some(encode size)`; no
/// full-frame BGRA copy is made). The same texture objects are reused round-robin: the consumer
/// must finish with a frame (encode or read back) before it is recycled (2-4 acquires later).
pub struct GpuFrame {
    pub texture: ID3D11Texture2D,
    /// `Some(w, h)`: `texture` is NV12 at the encode size (aligned allocation, crop to w x h).
    pub nv12: Option<(u32, u32)>,
    pub device_id: u64,
    pub(crate) frame_seq: u64,
    /// Keeps this texture's ring slot reserved while the frame (or a clone of the lease) lives.
    pub(crate) lease: Option<crate::gpu_sync::Lease>,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    /// CPU-readable staging texture shared by all frames of one duplicator and
    /// reused while (width, height, format) are unchanged.
    staging: StagingCache,
}

/// A GPU frame made from a texture the caller owns (encoder-limits test: no desktop duplication).
pub(crate) fn synthetic_frame(device: &ID3D11Device, ctx: &ID3D11DeviceContext, texture: ID3D11Texture2D, w: u32, h: u32) -> CapturedFrame {
    CapturedFrame {
        width: w,
        height: h,
        dirty_rects: 1,
        accumulated_frames: 1,
        data: FrameData::Gpu(GpuFrame {
            texture,
            nv12: None,
            device_id: u64::MAX - 1,
            frame_seq: 0,
            lease: None,
            device: device.clone(),
            ctx: ctx.clone(),
            staging: Default::default(),
        }),
    }
}

type StagingCache = std::sync::Arc<std::sync::Mutex<Option<(u32, u32, windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT, ID3D11Texture2D)>>>;

impl GpuFrame {
    pub fn read_bgra(&self, w: u32, h: u32, out: &mut Vec<u8>) -> Result<()> {
        if self.nv12.is_some() {
            return Err(HostError::Os("read_bgra: frame was pre-converted to NV12".into()));
        }
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            let mut cache = self.staging.lock().unwrap_or_else(|p| p.into_inner());
            let reuse = matches!(&*cache, Some((cw, ch, cf, _)) if (*cw, *ch, *cf) == (desc.Width, desc.Height, desc.Format));
            if !reuse {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                let mut t = None;
                self.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                let t = t.ok_or_else(|| HostError::Os("CreateTexture2D returned null".into()))?;
                *cache = Some((desc.Width, desc.Height, desc.Format, t));
            }
            let Some((_, _, _, ref staging_tex)) = *cache else {
                return Err(HostError::Os("staging texture missing".into()));
            };
            let staging = staging_tex.clone();
            self.ctx.CopyResource(&staging, &self.texture);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let row = (w * 4) as usize;
            out.clear();
            out.reserve(row * h as usize);
            for y in 0..h as usize {
                let p = (m.pData as *const u8).add(y * m.RowPitch as usize);
                out.extend_from_slice(std::slice::from_raw_parts(p, row));
            }
            self.ctx.Unmap(&staging, 0);
        }
        Ok(())
    }
}

pub struct DesktopDuplicator {
    name: String,
    device_id: u64,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    rect: Rect,
    size: (u32, u32),
    /// BGRA copy ring (fallback path). Lease-tracked: a slot is only rewritten once no frame / encoder
    /// submission references it (was a 2-slot round robin: rewritten under a pipelined AMF).
    copies: Vec<Option<ID3D11Texture2D>>,
    copy_slots: crate::gpu_sync::SlotSet,
    /// GPU completion event used after the BGRA copy (the NV12 ring has its own).
    sync: crate::gpu_sync::GpuEvent,
    /// Benchmark `tear` phase: NV12 readback sampler (created lazily).
    tear: Option<crate::gpu_sync::TearProbe>,
    refresh_hz: u32,
    staging: StagingCache,
    delivered_first: bool,
    /// Encode size of the NV12 frames the encoder wants (`None` = BGRA copy frames).
    nv12_target: Option<(u32, u32)>,
    nv12: Option<Nv12Conv>,
    /// The driver rejected the duplication surface as VideoProcessor input: stay on the copy path
    /// for the life of this duplicator (a re-open retries).
    nv12_disabled: bool,
    /// 0 = nothing logged yet, 1 = NV12 direct path logged, 2 = BGRA copy path logged.
    path_logged: u8,
    /// QPC ticks of the previous delivered frame's `LastPresentTime` (benchmark: DWM present cadence).
    last_present_qpc: i64,
    next_frame_seq: u64,
}

/// VideoProcessor converter from the duplication surface to NV12 (see [`DesktopDuplicator::acquire`]).
struct Nv12Conv {
    ring: D3dNv12Ring,
    in_size: (u32, u32),
    out_size: (u32, u32),
}

impl DesktopDuplicator {
    /// (Re)initialises duplication from scratch: new factory, full adapter and
    /// output enumeration, then picks the output named `prefer` if it is still
    /// attached, else the primary one, else the first attached one. The D3D11
    /// device is created on the chosen output's own adapter.
    pub fn open(prefer: Option<&str>) -> Result<Self> {
        Self::open_opts(prefer, false)
    }

    /// Like [`open`](Self::open), with `prefer_virtual` passed to
    /// [`pick_output_index_opts`] so virtual displays stay preferred if Windows
    /// renumbers them across logon/session changes.
    pub fn open_opts(prefer: Option<&str>, prefer_virtual: bool) -> Result<Self> {
        let mut all = enumerate_all()?;
        let infos: Vec<OutputInfo> = all.iter().map(|f| f.info.clone()).collect();
        let idx = pick_output_index_opts(&infos, prefer, prefer_virtual)
            .ok_or_else(|| HostError::Os("no attached DXGI output".into()))?;
        let Found { adapter, output, info } = all.swap_remove(idx);
        let refresh_hz = unsafe {
            let wname: Vec<u16> = info.name.encode_utf16().chain(Some(0)).collect();
            let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            if EnumDisplaySettingsW(PCWSTR(wname.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
                dm.dmDisplayFrequency
            } else {
                0
            }
        };
        let device_id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
        crate::control::log(
            crate::control::Level::Info,
            &format!(
                "capture: DXGI adapter '{}' output {} {:?} @{}Hz (adapter #{} output #{} dev#{})",
                info.adapter_name, info.name, info.desktop_rect, refresh_hz, info.adapter_index, info.output_index, device_id
            ),
        );
        unsafe {
            let output1: IDXGIOutput1 = output.cast()?;
            let base: IDXGIAdapter = adapter.cast()?;
            let mut device = None;
            let mut ctx = None;
            let video_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            if D3D11CreateDevice(
                &base,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                video_flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .is_err()
            {
                device = None;
                ctx = None;
                D3D11CreateDevice(
                    &base,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )?;
            }
            let device = device.ok_or_else(|| HostError::Os("no D3D11 device".into()))?;
            let ctx = ctx.ok_or_else(|| HostError::Os("no D3D11 context".into()))?;
            // Protect the shared D3D11 device across capture + hardware encoder (AMF/MF) threads.
            match device.cast::<ID3D10Multithread>() {
                Ok(mt) => {
                    let _ = mt.SetMultithreadProtected(true);
                }
                Err(e) => crate::control::log(
                    crate::control::Level::Warn,
                    &format!("capture: ID3D10Multithread unavailable ({e}); continuing without multithread lock"),
                ),
            }
            // Games first: the capture/convert queue yields to the 3D workload on the same GPU.
            crate::winperf::apply_gpu_priority(&device, "capture");
            let dup = output1.DuplicateOutput(&device)?;
            let rect = info.desktop_rect;
            let sync = crate::gpu_sync::GpuEvent::new(&device);
            crate::control::log(
                crate::control::Level::Info,
                &format!(
                    "capture: GPU sync before ReleaseFrame/AMF submit = {} (default off, RV_GPU_SYNC=1 enables; costs ~3 ms/frame); NV12/BGRA ring slots are lease-tracked",
                    if crate::gpu_sync::sync_enabled() { "on (ID3D11Query EVENT)" } else { "off" }
                ),
            );
            Ok(Self {
                name: info.name,
                device_id,
                device,
                ctx,
                dup,
                size: (rect.width() as u32, rect.height() as u32),
                rect,
                copies: (0..COPY_RING).map(|_| None).collect(),
                copy_slots: crate::gpu_sync::SlotSet::new(COPY_RING),
                sync,
                tear: None,
                refresh_hz,
                staging: Default::default(),
                delivered_first: false,
                nv12_target: None,
                nv12: None,
                nv12_disabled: false,
                path_logged: 0,
                last_present_qpc: 0,
                next_frame_seq: 1,
            })
        }
    }

    /// GDI device name of the duplicated output (e.g. `\\.\DISPLAY1`).
    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Output rectangle in virtual-desktop coordinates (for input mapping).
    pub fn desktop_rect(&self) -> Rect {
        self.rect
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Asks for frames already converted to NV12 (BT.709 limited) at `target` (the encode size),
    /// straight from the duplication surface; `None` = BGRA copy frames. Takes effect on the next
    /// `acquire`.
    pub fn set_nv12_target(&mut self, target: Option<(u32, u32)>) {
        if self.nv12_target != target {
            if target.is_some() && self.nv12_target.is_some() {
                self.nv12_disabled = false; // new size: worth another try
            }
            self.nv12_target = target;
        }
    }

    fn convert_nv12(&mut self, tex: &ID3D11Texture2D, in_size: (u32, u32), out_size: (u32, u32)) -> Result<(ID3D11Texture2D, crate::gpu_sync::Lease, f64)> {
        let stale = self.nv12.as_ref().is_none_or(|c| c.in_size != in_size || c.out_size != out_size);
        if stale {
            self.nv12 = None;
            let ring = D3dNv12Ring::new(&self.device, in_size, out_size, self.refresh_hz.max(60))?;
            self.nv12 = Some(Nv12Conv { ring, in_size, out_size });
        }
        match self.nv12.as_mut() {
            Some(c) => c.ring.convert_ephemeral(tex),
            None => Err(HostError::Os("nv12 converter missing".into())),
        }
    }

    /// Benchmark only: how often did DWM present on this output (`LastPresentTime`, QPC), and how long
    /// after the present did `AcquireNextFrame` hand the frame to us. Tells "DWM / the virtual monitor did not
    /// produce a frame" (present gap) apart from "we collected it late" (present -> acquire lag).
    fn bench_present_cadence(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
        use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
        let lp = info.LastPresentTime;
        if lp <= 0 {
            return;
        }
        let (mut freq, mut now) = (0i64, 0i64);
        unsafe {
            if QueryPerformanceFrequency(&mut freq).is_err() || QueryPerformanceCounter(&mut now).is_err() || freq <= 0 {
                return;
            }
        }
        let ms = |ticks: i64| ticks as f64 * 1000.0 / freq as f64;
        let mut gap = None;
        if self.last_present_qpc > 0 && lp > self.last_present_qpc {
            // Several presents folded into one acquire: report the per-present gap.
            let per = ms(lp - self.last_present_qpc) / f64::from(info.AccumulatedFrames.max(1));
            crate::bench::on_stage(crate::bench::Stage::DwmGap, per);
            gap = Some(per);
        }
        // Source-tearing hint: a game presenting faster than the monitor refreshes (VSync off).
        crate::bench::on_present(gap, self.refresh_hz, info.AccumulatedFrames);
        self.last_present_qpc = lp;
        crate::bench::on_stage(crate::bench::Stage::PresentLag, ms((now - lp).max(0)));
    }

    /// Waits up to `timeout_ms` for a new frame. `Ok(None)` means nothing new
    /// to encode: timeout, a cursor-only update (`AccumulatedFrames == 0`), or
    /// Errors (including `DXGI_ERROR_ACCESS_LOST`) are returned to the caller, which
    /// re-opens from scratch with a full re-enumeration.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            let t_acquired = std::time::Instant::now();
            if crate::bench::active() && info.AccumulatedFrames > 0 {
                self.bench_present_cadence(&info);
            }
            // On a static desktop (e.g. Winlogon/lock screen immediately after open),
            // DXGI may return AccumulatedFrames == 0 with a valid surface (LastPresentTime != 0).
            // Deliver that very first frame so the screen shows up right away.
            let initial_static = !self.delivered_first && info.LastPresentTime != 0;
            if info.AccumulatedFrames == 0 && !initial_static {
                // Static desktop: only pointer movement/shape changed.
                let _ = self.dup.ReleaseFrame();
                crate::bench::on_capture_skip(true);
                return Ok(None);
            }
            // Dirty/move rects are only used as a "did anything change" signal: the full list is
            // never fetched (no per-frame GetFrameDirtyRects call). The count is a byte-size
            // estimate, kept for diagnostics.
            // NOTE: frames with TotalMetadataBufferSize == 0 but AccumulatedFrames > 0 are delivered:
            // IddCx virtual displays and flip-model games often present real pixel updates without
            // dirty/move metadata, and skipping them left frozen regions on screen.
            let meta = info.TotalMetadataBufferSize;
            let dirty = meta / std::mem::size_of::<RECT>() as u32;
            if crate::bench::active() && meta > 0 {
                // Benchmark diagnostics only: how much of the screen did this present change, and where?
                let mut buf = vec![RECT::default(); dirty as usize + 1];
                let mut need = 0u32;
                let bytes = (buf.len() * std::mem::size_of::<RECT>()) as u32;
                if self.dup.GetFrameDirtyRects(bytes, buf.as_mut_ptr(), &mut need).is_ok() {
                    let n = (need as usize / std::mem::size_of::<RECT>()).min(buf.len());
                    crate::bench::on_dirty(&buf[..n].iter().map(|r| [r.left, r.top, r.right, r.bottom]).collect::<Vec<_>>(), self.size);
                }
            }
            let tex: ID3D11Texture2D = res
                .ok_or_else(|| HostError::Os("null desktop resource".into()))?
                .cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if self.size != (desc.Width, desc.Height) {
                self.copies.iter_mut().for_each(|c| *c = None);
                self.nv12 = None;
                self.size = (desc.Width, desc.Height);
            }

            // Fast path: convert the duplication surface straight to NV12 (VideoProcessor input
            // view on the DXGI texture) and release it: no 19.6 MB BGRA copy, only the 7.4 MB NV12.
            // Any failure falls back to the copy path below for this duplicator.
            if let Some(out) = self.nv12_target {
                use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB};
                let is_bgra = matches!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB);
                if !self.nv12_disabled && is_bgra {
                    let t_conv = std::time::Instant::now();
                    match self.convert_nv12(&tex, (desc.Width, desc.Height), out) {
                        Ok((nv, lease, _waited_ms)) => {
                            // `convert` already waited for the GPU (RV_GPU_SYNC): DWM may now reuse the
                            // duplication surface without racing the VideoProcessor read.
                            let conv_ms = t_conv.elapsed().as_secs_f64() * 1000.0;
                            // DXGI contract: no COM reference to the duplication surface may outlive ReleaseFrame().
                            drop(tex);
                            self.dup.ReleaseFrame()?;
                            if crate::bench::tear_active() {
                                self.tear_check(&nv, out);
                            }
                            crate::bench::on_capture(t_acquired.elapsed().as_secs_f64() * 1000.0, Some(conv_ms), true);
                            self.delivered_first = true;
                            if self.path_logged != 1 {
                                self.path_logged = 1;
                                crate::control::log(
                                    crate::control::Level::Info,
                                    &format!(
                                        "capture: path = VideoProcessor BGRA->NV12 straight from the duplication surface {}x{} -> {}x{} (no full-frame BGRA copy)",
                                        desc.Width, desc.Height, out.0, out.1
                                    ),
                                );
                            }
                            let seq = self.next_frame_seq;
                            self.next_frame_seq = self.next_frame_seq.wrapping_add(1).max(1);
                            return Ok(Some(CapturedFrame {
                                width: desc.Width,
                                height: desc.Height,
                                dirty_rects: dirty,
                                accumulated_frames: info.AccumulatedFrames,
                                data: FrameData::Gpu(GpuFrame {
                                    texture: nv,
                                    nv12: Some(out),
                                    device_id: self.device_id,
                                    frame_seq: seq,
                                    lease: Some(lease),
                                    device: self.device.clone(),
                                    ctx: self.ctx.clone(),
                                    staging: self.staging.clone(),
                                }),
                            }));
                        }
                        Err(e) => {
                            self.nv12_disabled = true;
                            self.nv12 = None;
                            crate::control::log(
                                crate::control::Level::Warn,
                                &format!("capture: VideoProcessor cannot read the duplication surface ({e}); using the BGRA copy path"),
                            );
                        }
                    }
                }
            }

            let (slot, lease) = self.copy_slots.acquire();
            if self.copies[slot].is_none() {
                let mut d = desc;
                d.Usage = D3D11_USAGE_DEFAULT;
                // RENDER_TARGET | SHADER_RESOURCE: accepted as a VideoProcessor input by all
                // drivers we know of (SHADER_RESOURCE alone is driver-dependent); CPU readback
                // goes through the staging copy, unaffected.
                d.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
                d.CPUAccessFlags = 0;
                d.MiscFlags = 0;
                let mut t = None;
                self.device.CreateTexture2D(&d, None, Some(&mut t))?;
                self.copies[slot] = t;
            }
            let copy = self.copies[slot]
                .clone()
                .ok_or_else(|| HostError::Os("copy texture creation returned null".into()))?;
            self.ctx.CopyResource(&copy, &tex);
            drop(tex);
            // Finish the copy on the GPU before DWM gets the duplication surface back.
            self.sync.settle();
            self.dup.ReleaseFrame()?;
            crate::bench::on_capture(t_acquired.elapsed().as_secs_f64() * 1000.0, None, false);
            self.delivered_first = true;
            if self.path_logged == 0 {
                self.path_logged = 2;
                crate::control::log(
                    crate::control::Level::Info,
                    "capture: path = BGRA copy of the duplication surface (encoder converts)",
                );
            }
            let seq = self.next_frame_seq;
            self.next_frame_seq = self.next_frame_seq.wrapping_add(1).max(1);
            Ok(Some(CapturedFrame {
                width: desc.Width,
                height: desc.Height,
                dirty_rects: dirty,
                accumulated_frames: info.AccumulatedFrames,
                data: FrameData::Gpu(GpuFrame {
                    texture: copy,
                    nv12: None,
                    device_id: self.device_id,
                    frame_seq: seq,
                    lease: Some(lease),
                    device: self.device.clone(),
                    ctx: self.ctx.clone(),
                    staging: self.staging.clone(),
                }),
            }))
        }
    }

    /// Benchmark `tear` phase: samples the converted NV12 frame at the top / middle / bottom and
    /// counts it as torn when the (flat-colour) test pattern is not uniform.
    fn tear_check(&mut self, nv12: &ID3D11Texture2D, visible: (u32, u32)) {
        let probe = self.tear.get_or_insert_with(|| crate::gpu_sync::TearProbe::new(&self.device));
        if let Some(px) = probe.sample(nv12, visible) {
            let torn = crate::gpu_sync::is_torn(&px);
            crate::bench::on_tear_check(torn, &px);
        }
    }
}

/// GDI fallback capture: BitBlt from the screen DC into a top-down 32-bit DIB
/// section. Slower than DXGI and misses some protected content, but works
/// where duplication is unavailable (virtual-display drivers, RDP, GPU resets).
pub struct GdiCapture {
    rect: Rect,
    screen: HDC,
    mem: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: u32,
    h: u32,
}

impl GdiCapture {
    pub fn new(rect: Rect) -> Result<Self> {
        let (w, h) = (rect.width().max(0) as u32, rect.height().max(0) as u32);
        if w == 0 || h == 0 {
            return Err(HostError::Os("GDI capture: empty rect".into()));
        }
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err(HostError::Os("GetDC(NULL) failed".into()));
            }
            let mem = CreateCompatibleDC(Some(screen));
            if mem.is_invalid() {
                ReleaseDC(None, screen);
                return Err(HostError::Os("CreateCompatibleDC failed".into()));
            }
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w as i32;
            bmi.bmiHeader.biHeight = -(h as i32); // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = match CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) if !bits.is_null() => b,
                _ => {
                    let _ = DeleteDC(mem);
                    ReleaseDC(None, screen);
                    return Err(HostError::Os("CreateDIBSection failed".into()));
                }
            };
            let old = SelectObject(mem, bmp.into());
            Ok(Self { rect, screen, mem, bmp, old, bits: bits as *mut u8, w, h })
        }
    }

    pub fn rect(&self) -> Rect {
        self.rect
    }

    pub fn grab(&mut self) -> Result<CapturedFrame> {
        unsafe {
            BitBlt(
                self.mem,
                0,
                0,
                self.w as i32,
                self.h as i32,
                Some(self.screen),
                self.rect.left,
                self.rect.top,
                SRCCOPY | CAPTUREBLT,
            )
            .map_err(|e| HostError::Os(format!("BitBlt: {e}")))?;
            let n = (self.w * self.h * 4) as usize;
            let mut v = std::slice::from_raw_parts(self.bits, n).to_vec();
            for px in v.chunks_exact_mut(4) {
                px[3] = 255; // GDI leaves alpha undefined
            }
            Ok(CapturedFrame::from_bgra(self.w, self.h, v))
        }
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem);
            ReleaseDC(None, self.screen);
        }
    }
}
