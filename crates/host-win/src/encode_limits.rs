//! "Encoder limits" test: how fast can this laptop's AMF encoder go, with no network and no capture.
//!
//! Synthetic BGRA textures (high-entropy moving pattern, 4 distinct frames cycled) are fed to the same
//! [`AmfEncoder`](crate::encode::amf::AmfEncoder) the stream uses (default preset / profile / pipeline depth:
//! nothing is changed). Per codec x resolution: an unpaced throughput run (max fps + per-frame latency
//! p50/p95), then paced runs at 60..240 fps that report whether the encoder keeps up. AV1 is only probed
//! (component creation); the streaming path has no AV1 encoder.

use serde_json::Value;
use std::sync::atomic::AtomicBool;

pub const RESOLUTIONS: [(u32, u32); 6] = [(1280, 720), (1920, 1080), (2340, 1080), (2560, 1600), (2800, 1752), (3840, 2160)];
pub const RATES: [u32; 6] = [60, 90, 120, 144, 165, 240];

pub struct Report {
    pub json: Value,
    pub md: String,
}

/// Nearest-rank percentile of an already sorted slice (same convention as the in-app bench).
pub fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank.min(sorted.len()) - 1]
}

/// Whether a paced run keeps up: delivered fps >= 95 % of target and p95 latency below 3 frame periods.
pub fn keeps_up(target: u32, fps: f64, p95_ms: f64) -> bool {
    fps >= f64::from(target) * 0.95 && p95_ms <= 3000.0 / f64::from(target.max(1))
}

/// Renders the report as Markdown (rows = codec x resolution).
pub fn markdown(rows: &[Value], av1: &str, adapter: &str) -> String {
    let mut s = String::from("# Giới hạn encoder laptop (AMF, không mạng)\n\n");
    s.push_str(&format!("- GPU: {adapter}\n- AV1: {av1}\n- Mẫu: 4 texture BGRA nhiễu chuyển động, preset/profile mặc định của app\n\n"));
    s.push_str("| Codec | Độ phân giải | Throughput fps | p50 ms | p95 ms | Max fps giữ nhịp | Chi tiết (đích: fps ra / p95) |\n|---|---|---|---|---|---|---|\n");
    for r in rows {
        let g = |k: &str| r.get(k).and_then(Value::as_f64).map_or("n/a".to_string(), |v| format!("{v:.1}"));
        let det = r
            .get("paced")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|p| {
                        let t = p.get("target").and_then(Value::as_u64).unwrap_or(0);
                        let f = p.get("fps").and_then(Value::as_f64).map_or("-".into(), |v| format!("{v:.0}"));
                        let l = p.get("p95_ms").and_then(Value::as_f64).map_or("-".into(), |v| format!("{v:.1}"));
                        let ok = p.get("keeps_up").and_then(Value::as_bool).unwrap_or(false);
                        format!("{t}:{f}/{l}{}", if ok { "" } else { "!" })
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let err = r.get("error").and_then(Value::as_str).map(|e| format!(" lỗi: {e}")).unwrap_or_default();
        s.push_str(&format!(
            "| {} | {}x{} | {} | {} | {} | {} | {}{} |\n",
            r.get("codec").and_then(Value::as_str).unwrap_or("?"),
            r.get("w").and_then(Value::as_u64).unwrap_or(0),
            r.get("h").and_then(Value::as_u64).unwrap_or(0),
            g("throughput_fps"),
            g("p50_ms"),
            g("p95_ms"),
            r.get("max_sustain_fps").and_then(Value::as_u64).map_or("0".into(), |v| v.to_string()),
            det,
            err
        ));
    }
    s.push_str("\n`!` = không giữ nhịp. Giữ nhịp: fps ra >= 95% đích và p95 <= 3 chu kỳ khung.\n");
    s
}

/// Runs the whole test (blocking, minutes). `progress` gets one status line per step; `cancel` aborts.
#[cfg(not(windows))]
pub fn run(_progress: &dyn Fn(&str), _cancel: &AtomicBool) -> Result<Report, String> {
    Err("encoder-limits test needs Windows + AMD AMF".into())
}

#[cfg(windows)]
pub fn run(progress: &dyn Fn(&str), cancel: &AtomicBool) -> Result<Report, String> {
    imp::run(progress, cancel)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use serde_json::json;
    use crate::capture::CapturedFrame;
    use crate::encode::amf::{probe_encoder_component, AmfCodec, AmfEncoder};
    use crate::encode::amf_ffi::AMF_COMPONENT_AV1;
    use crate::encode::EncoderConfig;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use windows::core::Interface;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn pattern(w: u32, h: u32, k: u32) -> Vec<u8> {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ u64::from(k + 1));
        let mut v = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let bars = ((y + k * 7) / 18).is_multiple_of(2);
            let row = &mut v[(y * w * 4) as usize..((y + 1) * w * 4) as usize];
            for x in 0..w {
                let n = (rng.next() >> 56) as u8;
                let g = ((x + k * 11) * 255 / w) as u8;
                let o = (x * 4) as usize;
                let noise = (y / 90 + k).is_multiple_of(5);
                let (b, gr, r) = if noise { (n, n.wrapping_add(40), n.wrapping_sub(40)) } else if bars && (((x + k * 5) / 9) ^ (y / 18)) & 1 == 0 { (235, 235, 235) } else { (g, 255 - g, (y * 255 / h) as u8) };
                row[o] = b;
                row[o + 1] = gr;
                row[o + 2] = r;
                row[o + 3] = 255;
            }
        }
        v
    }

    fn make_frames(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, w: u32, h: u32) -> Result<Vec<CapturedFrame>, String> {
        let mut out = Vec::new();
        for k in 0..4u32 {
            let data = pattern(w, h, k);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), SysMemPitch: w * 4, SysMemSlicePitch: 0 };
            let mut tex = None;
            unsafe { dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.map_err(|e| format!("CreateTexture2D {w}x{h}: {e}"))?;
            let tex = tex.ok_or("CreateTexture2D returned null")?;
            out.push(crate::capture_win::synthetic_frame(dev, ctx, tex, w, h));
        }
        Ok(out)
    }

    /// One run: `target == 0` -> unpaced. Returns (fps, p50 ms, p95 ms, frames).
    fn run_one(codec: AmfCodec, w: u32, h: u32, target: u32, secs: f64, frames: &[CapturedFrame], cancel: &AtomicBool) -> Result<(f64, f64, f64, usize), String> {
        let fps = if target == 0 { 240 } else { target };
        let bitrate = ((u64::from(w) * u64::from(h) * u64::from(fps)) / 10).clamp(8_000_000, 150_000_000) as u32;
        let cfg = EncoderConfig { width: w, height: h, fps, bitrate_bps: bitrate, reliable_link: false };
        let mut enc = AmfEncoder::new(codec, cfg, &frames[0]).map_err(|e| e.to_string())?;
        let period = if target > 0 { Some(Duration::from_secs_f64(1.0 / f64::from(target))) } else { None };
        let warm = Duration::from_millis(500);
        let t0 = Instant::now();
        let mut next = t0;
        let mut lat: Vec<f64> = Vec::new();
        let mut done = 0usize;
        let mut i = 0usize;
        let mut meas_start: Option<Instant> = None;
        let mut meas_frames = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("đã hủy".into());
            }
            let now = Instant::now();
            let el = now.duration_since(t0);
            if el > warm + Duration::from_secs_f64(secs) {
                break;
            }
            if el > warm && meas_start.is_none() {
                meas_start = Some(now);
            }
            if let Some(p) = period {
                if now < next {
                    let units = enc.poll_outputs(Duration::from_micros(200)).map_err(|e| e.to_string())?;
                    account(&units, meas_start.is_some(), &mut lat, &mut meas_frames);
                    done += units.len();
                    continue;
                }
                next += p;
                if now > next + p * 5 {
                    next = now + p;
                }
            }
            let key = i == 0;
            let mut units = enc.encode_frame_units(&frames[i % frames.len()], key).map_err(|e| e.to_string())?;
            i += 1;
            units.extend(enc.poll_outputs(Duration::ZERO).map_err(|e| e.to_string())?);
            account(&units, meas_start.is_some(), &mut lat, &mut meas_frames);
            done += units.len();
        }
        let dt = meas_start.map_or(secs, |s| s.elapsed().as_secs_f64()).max(0.001);
        lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let _ = done;
        Ok((meas_frames as f64 / dt, pct(&lat, 50.0), pct(&lat, 95.0), meas_frames))
    }

    fn account(units: &[crate::encode::EncodedUnit], measuring: bool, lat: &mut Vec<f64>, frames: &mut usize) {
        if !measuring {
            return;
        }
        for u in units {
            lat.push(u.done.duration_since(u.submitted).as_secs_f64() * 1000.0);
            *frames += 1;
        }
    }

    pub fn run(progress: &dyn Fn(&str), cancel: &AtomicBool) -> Result<Report, String> {
        let mut dev = None;
        let mut ctx = None;
        unsafe {
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))
        }
        .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        let dev: ID3D11Device = dev.ok_or("no D3D11 device")?;
        let ctx: ID3D11DeviceContext = ctx.ok_or("no D3D11 context")?;
        if let Ok(mt) = dev.cast::<windows::Win32::Graphics::Direct3D10::ID3D10Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let adapter = unsafe {
            dev.cast::<IDXGIDevice>().ok().and_then(|d| d.GetAdapter().ok()).and_then(|a: IDXGIAdapter| a.GetDesc().ok()).map(|d| {
                let n = &d.Description;
                let end = n.iter().position(|&c| c == 0).unwrap_or(n.len());
                String::from_utf16_lossy(&n[..end])
            })
        }
        .unwrap_or_else(|| "?".into());
        let av1 = match probe_encoder_component(&dev, AMF_COMPONENT_AV1) {
            Ok(()) => "AMF tạo được AMFVideoEncoder_AV1 (VCN hỗ trợ; đường stream của app chưa dùng AV1)".to_string(),
            Err(e) => format!("không khả dụng ({e})"),
        };
        progress(&format!("GPU {adapter}; AV1: {av1}"));
        let mut rows = Vec::new();
        for (name, codec) in [("HEVC", AmfCodec::Hevc), ("H.264", AmfCodec::H264)] {
            for (w, h) in RESOLUTIONS {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                progress(&format!("{name} {w}x{h}: throughput"));
                let frames = make_frames(&dev, &ctx, w, h)?;
                let mut row = json!({"codec": name, "w": w, "h": h});
                match run_one(codec, w, h, 0, 3.0, &frames, cancel) {
                    Err(e) => {
                        row["error"] = json!(e);
                        rows.push(row);
                        continue;
                    }
                    Ok((fps, p50, p95, n)) => {
                        row["throughput_fps"] = json!(fps);
                        row["p50_ms"] = json!(p50);
                        row["p95_ms"] = json!(p95);
                        row["frames"] = json!(n);
                    }
                }
                let tput = row["throughput_fps"].as_f64().unwrap_or(0.0);
                let mut paced = Vec::new();
                let mut max_ok = 0u32;
                for r in RATES {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if f64::from(r) > tput * 1.25 {
                        paced.push(json!({"target": r, "skipped": "vượt xa throughput", "keeps_up": false}));
                        continue;
                    }
                    progress(&format!("{name} {w}x{h}: {r} fps"));
                    match run_one(codec, w, h, r, 2.0, &frames, cancel) {
                        Ok((fps, p50, p95, _)) => {
                            let ok = keeps_up(r, fps, p95);
                            paced.push(json!({"target": r, "fps": fps, "p50_ms": p50, "p95_ms": p95, "keeps_up": ok}));
                            if ok {
                                max_ok = r;
                            } else {
                                break;
                            }
                        }
                        Err(e) => {
                            paced.push(json!({"target": r, "error": e, "keeps_up": false}));
                            break;
                        }
                    }
                }
                row["paced"] = json!(paced);
                row["max_sustain_fps"] = json!(max_ok);
                rows.push(row);
            }
        }
        let md = markdown(&rows, &av1, &adapter);
        Ok(Report { json: json!({"adapter": adapter, "av1": av1, "results": rows}), md })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percentile_nearest_rank() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert_eq!(pct(&v, 50.0), 5.0);
        assert_eq!(pct(&v, 95.0), 10.0);
        assert!(pct(&[], 50.0).is_nan());
    }

    #[test]
    fn keep_up_rule() {
        assert!(keeps_up(120, 119.0, 10.0));
        assert!(!keeps_up(120, 100.0, 10.0));
        assert!(!keeps_up(120, 120.0, 40.0));
    }

    #[test]
    fn markdown_has_row() {
        let rows = vec![json!({"codec":"HEVC","w":1920,"h":1080,"throughput_fps":300.0,"p50_ms":3.0,"p95_ms":5.0,"max_sustain_fps":240,
            "paced":[{"target":240,"fps":239.0,"p95_ms":5.0,"keeps_up":true}]})];
        let md = markdown(&rows, "n/a", "gpu");
        assert!(md.contains("| HEVC | 1920x1080 | 300.0 |"));
        assert!(md.contains("240:239/5.0"));
    }
}
