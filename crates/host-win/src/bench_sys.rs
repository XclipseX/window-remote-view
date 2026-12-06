//! System-level counters for the in-app benchmark (`bench.rs`): GPU engine utilisation (PDH
//! `\GPU Engine(*)\Utilization Percentage`), process / system CPU, RAM, DXGI adapter memory and the
//! timer resolution in effect. Read-only. Off Windows everything returns empty values, and the
//! pure parsing / aggregation helpers stay unit-testable anywhere.

use std::collections::BTreeMap;

/// One `\GPU Engine(*)` instance name, parsed: `pid_1234_luid_0x00000000_0x0000F0A5_phys_0_eng_3_engtype_VideoProcessing`
/// -> (pid, engine key = `luid_..._phys_0_eng_3`, engine type).
pub fn parse_gpu_instance(name: &str) -> Option<(u32, String, String)> {
    let rest = name.strip_prefix("pid_")?;
    let (pid, rest) = rest.split_once('_')?;
    let pid: u32 = pid.parse().ok()?;
    let (key, ty) = rest.split_once("_engtype_")?;
    if ty.is_empty() {
        return None;
    }
    Some((pid, key.to_string(), ty.to_string()))
}

/// Task-Manager style aggregation: utilisation of one physical engine = sum over all processes on
/// it; per engine type the busiest engine instance is reported. Returns (all processes, `own_pid`).
pub fn aggregate_gpu(items: &[(String, f64)], own_pid: u32) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let mut total: BTreeMap<(String, String), f64> = BTreeMap::new();
    let mut own: BTreeMap<(String, String), f64> = BTreeMap::new();
    for (name, v) in items {
        let Some((pid, key, ty)) = parse_gpu_instance(name) else { continue };
        let v = v.max(0.0);
        *total.entry((ty.clone(), key.clone())).or_insert(0.0) += v;
        if pid == own_pid {
            *own.entry((ty, key)).or_insert(0.0) += v;
        }
    }
    let fold = |m: BTreeMap<(String, String), f64>| {
        let mut out: BTreeMap<String, f64> = BTreeMap::new();
        for ((ty, _), v) in m {
            let e = out.entry(ty).or_insert(0.0);
            if v > *e {
                *e = v;
            }
        }
        out
    };
    (fold(total), fold(own))
}

#[derive(Debug, Clone, Default)]
pub struct VramInfo {
    pub name: String,
    pub used_mb: f64,
    pub budget_mb: f64,
}

#[derive(Debug, Clone, Default)]
pub struct SysSample {
    /// This process, % of the whole machine (all logical CPUs = 100 %).
    pub proc_cpu_pct: f64,
    pub sys_cpu_pct: f64,
    pub ram_used_mb: f64,
    pub ram_total_mb: f64,
    pub proc_ws_mb: f64,
    /// Engine type (`3D`, `VideoProcessing`, `Copy`, `VideoEncode`, `Compute_0`, ...) -> busiest-engine %.
    pub gpu_total: BTreeMap<String, f64>,
    pub gpu_own: BTreeMap<String, f64>,
    pub vram: Vec<VramInfo>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TimerRes {
    pub min_ms: f64,
    pub max_ms: f64,
    pub cur_ms: f64,
}

/// Windows power mode / plan and AC/battery state captured for the benchmark report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerInfo {
    pub overlay_name: Option<String>,
    pub overlay_guid: Option<String>,
    pub scheme_name: Option<String>,
    pub scheme_guid: Option<String>,
    /// `"AC"`, `"Battery"`, or `"Unknown"`.
    pub ac_status: String,
    pub battery_pct: Option<u8>,
}

impl PowerInfo {
    /// Human-readable one-line summary for Markdown headers and static notes.
    pub fn mode_summary(&self) -> String {
        match (&self.overlay_name, &self.overlay_guid, &self.scheme_name, &self.scheme_guid) {
            (Some(on), Some(og), Some(sn), Some(sg)) => format!("{on} ({og}) / plan {sn} ({sg})"),
            (Some(on), Some(og), _, _) => format!("{on} ({og})"),
            (_, _, Some(sn), Some(sg)) => format!("{sn} ({sg})"),
            _ => "unknown".into(),
        }
    }

    pub fn source_summary(&self) -> String {
        let src = if self.ac_status.is_empty() { "Unknown" } else { &self.ac_status };
        match self.battery_pct {
            Some(pct) => format!("{src} ({pct}%)"),
            None => src.to_string(),
        }
    }
}

/// Maps well-known Windows Power Mode overlay and classic power plan GUIDs to readable names.
pub fn power_scheme_label(guid: &str) -> &'static str {
    match guid.trim().to_ascii_lowercase().as_str() {
        // Windows 10/11 Power Mode overlay GUIDs (PowerGetEffectiveOverlayScheme)
        "961cc777-2547-4f9d-8174-7d86181b8a7a" => "Best power efficiency",
        "00000000-0000-0000-0000-000000000000" => "Balanced (overlay)",
        "ded574b5-45a0-4f42-8737-46345c09c238" => "Best performance",
        "3af9b8d9-7c97-431d-ad78-34a8bfea439f" => "Better battery",
        // Classic Windows Power Plan GUIDs (PowerGetActiveScheme)
        "a1841308-3541-4fab-bc81-f71556f20b4a" => "Power saver",
        "381b4222-f694-41f0-9685-ff5bb260df2e" => "Balanced",
        "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c" => "High performance",
        "e9a42b02-d5df-448d-aa00-03f14749eb61" => "Ultimate Performance",
        _ => "Custom / OEM",
    }
}

#[cfg(windows)]
pub use win::*;
#[cfg(not(windows))]
pub use stub::*;

#[cfg(not(windows))]
mod stub {
    use super::*;
    #[derive(Default)]
    pub struct Sampler;
    impl Sampler {
        pub fn new() -> Self {
            Sampler
        }
        pub fn sample(&mut self) -> SysSample {
            SysSample::default()
        }
    }
    pub fn timer_resolution() -> Option<TimerRes> {
        None
    }
    pub fn power_info() -> PowerInfo {
        PowerInfo { ac_status: "Unknown".into(), ..Default::default() }
    }
    pub fn cpu_cores() -> u32 {
        std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::Foundation::{FILETIME, HLOCAL, LocalFree};
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
        DXGI_QUERY_VIDEO_MEMORY_INFO,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    use windows::Win32::System::Performance::{
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
    };
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};

    const PDH_MORE_DATA: u32 = 0x8000_07D2;

    fn ft(f: FILETIME) -> u64 {
        (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
    }

    pub fn cpu_cores() -> u32 {
        std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
    }

    /// `NtQueryTimerResolution` (100 ns units): the system timer resolution really in effect now
    /// (the finest request any process holds, e.g. our `timeBeginPeriod(1)`).
    pub fn timer_resolution() -> Option<TimerRes> {
        type NtQtr = unsafe extern "system" fn(*mut u32, *mut u32, *mut u32) -> i32;
        unsafe {
            let h = GetModuleHandleW(windows::core::w!("ntdll.dll")).ok()?;
            let p = GetProcAddress(h, windows::core::s!("NtQueryTimerResolution"))?;
            let f: NtQtr = std::mem::transmute(p);
            let (mut min, mut max, mut cur) = (0u32, 0u32, 0u32);
            if f(&mut min, &mut max, &mut cur) != 0 {
                return None;
            }
            // `min` is the coarsest (largest) period, `max` the finest.
            Some(TimerRes { min_ms: f64::from(min) / 1e4, max_ms: f64::from(max) / 1e4, cur_ms: f64::from(cur) / 1e4 })
        }
    }

    fn format_guid(g: &windows::core::GUID) -> String {
        format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            g.data1,
            g.data2,
            g.data3,
            g.data4[0],
            g.data4[1],
            g.data4[2],
            g.data4[3],
            g.data4[4],
            g.data4[5],
            g.data4[6],
            g.data4[7],
        )
    }

    /// Reads the active Windows power mode overlay (`PowerGetEffectiveOverlayScheme`), classic power plan
    /// (`PowerGetActiveScheme`), and AC/battery status (`GetSystemPowerStatus`). Uses dynamic lookup in
    /// `powrprof.dll` so MinGW/older SDK import libraries never fail to link.
    pub fn power_info() -> PowerInfo {
        let mut info = PowerInfo { ac_status: "Unknown".into(), ..Default::default() };
        unsafe {
            let mut sps = SYSTEM_POWER_STATUS::default();
            if GetSystemPowerStatus(&mut sps).is_ok() {
                info.ac_status = match sps.ACLineStatus {
                    0 => "Battery".into(),
                    1 => "AC".into(),
                    _ => "Unknown".into(),
                };
                if sps.BatteryLifePercent <= 100 {
                    info.battery_pct = Some(sps.BatteryLifePercent);
                }
            }
            if let Ok(h) = LoadLibraryExW(windows::core::w!("powrprof.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) {
                type GetOverlayFn = unsafe extern "system" fn(*mut windows::core::GUID) -> u32;
                if let Some(p) = GetProcAddress(h, windows::core::s!("PowerGetEffectiveOverlayScheme")) {
                    let f: GetOverlayFn = std::mem::transmute(p);
                    let mut g = windows::core::GUID::zeroed();
                    if f(&mut g) == 0 {
                        let gs = format_guid(&g);
                        info.overlay_name = Some(power_scheme_label(&gs).to_string());
                        info.overlay_guid = Some(gs);
                    }
                }
                type GetActiveFn = unsafe extern "system" fn(*mut std::ffi::c_void, *mut *mut windows::core::GUID) -> u32;
                if let Some(p) = GetProcAddress(h, windows::core::s!("PowerGetActiveScheme")) {
                    let f: GetActiveFn = std::mem::transmute(p);
                    let mut ptr: *mut windows::core::GUID = std::ptr::null_mut();
                    if f(std::ptr::null_mut(), &mut ptr) == 0 && !ptr.is_null() {
                        let gs = format_guid(&*ptr);
                        let _ = LocalFree(Some(HLOCAL(ptr as _)));
                        info.scheme_name = Some(power_scheme_label(&gs).to_string());
                        info.scheme_guid = Some(gs);
                    }
                }
            }
        }
        info
    }

    struct Pdh {
        query: PDH_HQUERY,
        counter: PDH_HCOUNTER,
    }

    impl Pdh {
        fn open() -> Option<Self> {
            unsafe {
                let mut q = PDH_HQUERY::default();
                if PdhOpenQueryW(PCWSTR::null(), 0, &mut q) != 0 {
                    return None;
                }
                let path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0".encode_utf16().collect();
                let mut c = PDH_HCOUNTER::default();
                if PdhAddEnglishCounterW(q, PCWSTR(path.as_ptr()), 0, &mut c) != 0 {
                    PdhCloseQuery(q);
                    return None;
                }
                // Rate counters need two samples: this is the baseline.
                let _ = PdhCollectQueryData(q);
                Some(Self { query: q, counter: c })
            }
        }

        fn read(&mut self) -> Vec<(String, f64)> {
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return Vec::new();
                }
                let (mut size, mut count) = (0u32, 0u32);
                let r = PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None);
                if r != PDH_MORE_DATA || size == 0 {
                    return Vec::new();
                }
                // 8-byte aligned backing store; the name strings live behind the item array.
                let mut buf = vec![0u64; (size as usize).div_ceil(8) + 1];
                let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
                if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)) != 0 {
                    return Vec::new();
                }
                let mut out = Vec::with_capacity(count as usize);
                for i in 0..count as usize {
                    let it = &*items.add(i);
                    if it.FmtValue.CStatus != 0 || it.szName.is_null() {
                        continue;
                    }
                    let name = it.szName.to_string().unwrap_or_default();
                    out.push((name, it.FmtValue.Anonymous.doubleValue));
                }
                out
            }
        }
    }

    impl Drop for Pdh {
        fn drop(&mut self) {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }

    pub struct Sampler {
        pdh: Option<Pdh>,
        pid: u32,
        last_proc: Option<(u64, u64)>, // (process kernel+user, system kernel+user) in 100 ns
        last_sys: Option<(u64, u64)>,  // (system busy, system total)
    }

    impl Sampler {
        pub fn new() -> Self {
            let mut s = Self { pdh: Pdh::open(), pid: std::process::id(), last_proc: None, last_sys: None };
            let _ = s.cpu(); // baseline
            s
        }

        fn cpu(&mut self) -> (f64, f64) {
            unsafe {
                let (mut idle, mut kern, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
                if GetSystemTimes(Some(&mut idle), Some(&mut kern), Some(&mut user)).is_err() {
                    return (0.0, 0.0);
                }
                let (mut c, mut e, mut pk, mut pu) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
                if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut pk, &mut pu).is_err() {
                    return (0.0, 0.0);
                }
                // `kern` already includes idle time.
                let total = ft(kern) + ft(user);
                let busy = total.saturating_sub(ft(idle));
                let proc = ft(pk) + ft(pu);
                let mut out = (0.0, 0.0);
                if let (Some((pp, _)), Some((_, st))) = (self.last_proc, self.last_sys) {
                    let dt = total.saturating_sub(st).max(1) as f64;
                    out.0 = (proc.saturating_sub(pp) as f64 / dt * 100.0).clamp(0.0, 100.0);
                }
                if let Some((sb, st)) = self.last_sys {
                    let dt = total.saturating_sub(st).max(1) as f64;
                    out.1 = (busy.saturating_sub(sb) as f64 / dt * 100.0).clamp(0.0, 100.0);
                }
                self.last_proc = Some((proc, total));
                self.last_sys = Some((busy, total));
                out
            }
        }

        fn vram() -> Vec<VramInfo> {
            let mut out = Vec::new();
            unsafe {
                let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
                let mut i = 0;
                while let Ok(a) = f.EnumAdapters1(i) {
                    i += 1;
                    let Ok(d) = a.GetDesc1() else { continue };
                    let name_end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                    let name = String::from_utf16_lossy(&d.Description[..name_end]);
                    if name.contains("Microsoft Basic Render") {
                        continue;
                    }
                    let Ok(a3) = a.cast::<IDXGIAdapter3>() else { continue };
                    let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                    if a3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).is_ok() {
                        out.push(VramInfo {
                            name,
                            used_mb: info.CurrentUsage as f64 / 1_048_576.0,
                            budget_mb: info.Budget as f64 / 1_048_576.0,
                        });
                    }
                }
            }
            out
        }

        pub fn sample(&mut self) -> SysSample {
            let mut s = SysSample::default();
            let (p, sy) = self.cpu();
            s.proc_cpu_pct = p;
            s.sys_cpu_pct = sy;
            unsafe {
                let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
                if GlobalMemoryStatusEx(&mut m).is_ok() {
                    s.ram_total_mb = m.ullTotalPhys as f64 / 1_048_576.0;
                    s.ram_used_mb = (m.ullTotalPhys - m.ullAvailPhys) as f64 / 1_048_576.0;
                }
                let mut pc = PROCESS_MEMORY_COUNTERS { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
                if GetProcessMemoryInfo(GetCurrentProcess(), &mut pc, pc.cb).is_ok() {
                    s.proc_ws_mb = pc.WorkingSetSize as f64 / 1_048_576.0;
                }
            }
            if let Some(p) = self.pdh.as_mut() {
                let items = p.read();
                let (t, o) = aggregate_gpu(&items, self.pid);
                s.gpu_total = t;
                s.gpu_own = o;
            }
            s.vram = Self::vram();
            s
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gpu_instance_names() {
        let n = "pid_1234_luid_0x00000000_0x0000F0A5_phys_0_eng_3_engtype_VideoProcessing";
        let (pid, key, ty) = parse_gpu_instance(n).unwrap();
        assert_eq!(pid, 1234);
        assert_eq!(key, "luid_0x00000000_0x0000F0A5_phys_0_eng_3");
        assert_eq!(ty, "VideoProcessing");
        assert!(parse_gpu_instance("garbage").is_none());
        assert!(parse_gpu_instance("pid_x_luid_1_engtype_3D").is_none());
        assert!(parse_gpu_instance("pid_5_luid_1_phys_0_eng_0_engtype_").is_none());
    }

    #[test]
    fn aggregates_like_task_manager() {
        let items = vec![
            ("pid_10_luid_0x0_0x1_phys_0_eng_0_engtype_3D".to_string(), 40.0),
            ("pid_20_luid_0x0_0x1_phys_0_eng_0_engtype_3D".to_string(), 25.0), // same engine: 65 total
            ("pid_20_luid_0x0_0x1_phys_0_eng_1_engtype_3D".to_string(), 10.0),
            ("pid_20_luid_0x0_0x1_phys_0_eng_5_engtype_VideoProcessing".to_string(), 12.5),
            ("junk".to_string(), 99.0),
        ];
        let (t, o) = aggregate_gpu(&items, 20);
        assert_eq!(t["3D"], 65.0);
        assert_eq!(t["VideoProcessing"], 12.5);
        assert_eq!(o["3D"], 25.0);
        assert_eq!(o["VideoProcessing"], 12.5);
        let (_, none) = aggregate_gpu(&items, 999);
        assert!(none.is_empty());
    }

    #[test]
    fn maps_windows_power_guids_and_summaries() {
        assert_eq!(power_scheme_label("961cc777-2547-4f9d-8174-7d86181b8a7a"), "Best power efficiency");
        assert_eq!(power_scheme_label("DED574B5-45A0-4F42-8737-46345C09C238"), "Best performance");
        assert_eq!(power_scheme_label("381b4222-f694-41f0-9685-ff5bb260df2e"), "Balanced");
        assert_eq!(power_scheme_label("11111111-2222-3333-4444-555555555555"), "Custom / OEM");
        let p = PowerInfo {
            overlay_name: Some("Best performance".into()),
            overlay_guid: Some("ded574b5-45a0-4f42-8737-46345c09c238".into()),
            scheme_name: Some("Balanced".into()),
            scheme_guid: Some("381b4222-f694-41f0-9685-ff5bb260df2e".into()),
            ac_status: "AC".into(),
            battery_pct: Some(100),
        };
        assert!(p.mode_summary().contains("Best performance"));
        assert!(p.mode_summary().contains("381b4222"));
        assert_eq!(p.source_summary(), "AC (100%)");
    }
}
