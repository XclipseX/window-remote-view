//! Windows scheduling / power-throttling helpers used to keep the host from competing with a
//! game running on the same (integrated) GPU:
//!
//! - [`allow_fine_timer_resolution`]: `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`, so that
//!   `timeBeginPeriod(1)` is honoured on Windows 11 even for a background / SYSTEM process.
//! - [`eco_qos_this_thread`] / [`full_speed_this_thread`]: per-thread EcoQoS (efficiency cores,
//!   low clocks) for non-critical threads, explicit opt-out for the video / session threads.
//! - [`apply_gpu_priority`]: lowers the GPU scheduling priority of the capture / convert device
//!   (`IDXGIDevice::SetGPUThreadPriority`) so the game's queue is served first.
//! - [`foreground_is_fullscreen`]: cheap "a game is on top" check (window covers its monitor).
//!
//! Everything is a no-op off Windows.

use std::sync::atomic::{AtomicBool, Ordering};

/// `game_priority` setting (default on): lower GPU priority of the capture/convert device.
static GAME_PRIORITY: AtomicBool = AtomicBool::new(true);

pub fn set_game_priority(on: bool) {
    GAME_PRIORITY.store(on, Ordering::Relaxed);
}

pub fn game_priority() -> bool {
    // A benchmark A/B phase may override the setting temporarily (never persisted).
    crate::bench::game_priority_override().unwrap_or_else(|| GAME_PRIORITY.load(Ordering::Relaxed))
}

/// GPU thread priority applied when `game_priority` is on (range -7..=7, 0 = default).
pub const GAME_GPU_PRIORITY: i32 = -3;

/// Window classes of the desktop shell: a window of these covering the monitor is not a game.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_shell_class(class: &str) -> bool {
    matches!(class, "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use windows::core::Interface;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::ID3D11Device;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation, SetThreadInformation,
        ThreadPowerThrottling, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow, GetWindowRect};

    fn log(level: crate::control::Level, m: &str) {
        crate::control::log(level, m);
    }

    /// Process-wide: do not throttle timer resolution (`StateMask = 0` with the control bit set =
    /// "opt out of throttling") and keep execution speed un-throttled.
    pub fn allow_fine_timer_resolution() {
        let st = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION | PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        let r = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &st as *const _ as *const c_void,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        match r {
            Ok(()) => log(
                crate::control::Level::Info,
                "timer: power throttling disabled for this process (IGNORE_TIMER_RESOLUTION honoured on Win11)",
            ),
            Err(e) => log(
                crate::control::Level::Info,
                &format!("timer: SetProcessInformation(PowerThrottling) not applied ({e}); older Windows is fine"),
            ),
        }
    }

    fn set_thread_throttling(eco: bool) -> windows::core::Result<()> {
        let st = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: if eco { THREAD_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
        };
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                &st as *const _ as *const c_void,
                std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            )
        }
    }

    /// EcoQoS for the calling (non-critical) thread. Failure is harmless (Windows < 11 / policy).
    pub fn eco_qos_this_thread(name: &str) {
        if let Err(e) = set_thread_throttling(true) {
            crate::logfile::write_line("debug", &format!("qos: EcoQoS({name}) not applied: {e}"));
        }
    }

    /// Explicit "never throttle" for latency-critical threads (video, session).
    pub fn full_speed_this_thread(name: &str) {
        if let Err(e) = set_thread_throttling(false) {
            crate::logfile::write_line("debug", &format!("qos: full-speed({name}) not applied: {e}"));
        }
    }

    /// Registers the calling thread with MMCSS as "Audio": the WASAPI loopback thread keeps getting
    /// CPU slices (no glitches) when a game saturates the cores.
    pub fn mmcss_audio_this_thread() {
        use windows::core::w;
        use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
        let mut idx = 0u32;
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut idx) } {
            // The registration lives as long as the thread: the handle is intentionally not reverted.
            Ok(_) => crate::logfile::write_line("debug", "audio: thread registered with MMCSS (Audio)"),
            Err(e) => crate::logfile::write_line("debug", &format!("audio: MMCSS registration failed: {e}")),
        }
    }

    /// Registers a latency-critical video/capture thread with MMCSS as "Games" so Windows schedules it
    /// ahead of background tasks (cuts p99 capture/submit tail latency). Failure is harmless.
    pub fn mmcss_games_this_thread(name: &str) {
        use windows::core::w;
        use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
        let mut idx = 0u32;
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Games"), &mut idx) } {
            // The registration lives as long as the thread: the handle is intentionally not reverted.
            Ok(_) => crate::logfile::write_line("debug", &format!("{name}: thread registered with MMCSS (Games)")),
            Err(e) => crate::logfile::write_line("debug", &format!("{name}: MMCSS(Games) registration failed: {e}")),
        }
    }

    /// Lowers the GPU scheduling priority of `device` when `game_priority` is on.
    pub fn apply_gpu_priority(device: &ID3D11Device, what: &str) {
        if !game_priority() {
            log(crate::control::Level::Info, &format!("{what}: GPU priority left at default (game_priority off)"));
            return;
        }
        let Ok(dxgi) = device.cast::<IDXGIDevice>() else {
            log(crate::control::Level::Warn, &format!("{what}: IDXGIDevice unavailable; GPU priority unchanged"));
            return;
        };
        match unsafe { dxgi.SetGPUThreadPriority(GAME_GPU_PRIORITY) } {
            Ok(()) => {
                let now = unsafe { dxgi.GetGPUThreadPriority().unwrap_or(i32::MIN) };
                log(
                    crate::control::Level::Info,
                    &format!("{what}: GPU thread priority {GAME_GPU_PRIORITY} (read back {now}) so games keep the GPU (game_priority on)"),
                );
            }
            Err(e) => log(
                crate::control::Level::Warn,
                &format!("{what}: SetGPUThreadPriority({GAME_GPU_PRIORITY}) failed: {e}"),
            ),
        }
    }

    /// True when the foreground window covers its whole monitor and is not the desktop shell
    /// (exclusive / borderless fullscreen game, F11 browser, video player...).
    pub fn foreground_is_fullscreen() -> bool {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return false;
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err() {
                return false;
            }
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
            if mon.is_invalid() {
                return false;
            }
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut mi).as_bool() {
                return false;
            }
            let m = mi.rcMonitor;
            if !(r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom) {
                return false;
            }
            let mut buf = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
            !is_shell_class(&String::from_utf16_lossy(&buf[..n.min(buf.len())]))
        }
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub fn allow_fine_timer_resolution() {}
#[cfg(not(windows))]
pub fn eco_qos_this_thread(_name: &str) {}
#[cfg(not(windows))]
pub fn full_speed_this_thread(_name: &str) {}
#[cfg(not(windows))]
pub fn mmcss_audio_this_thread() {}
#[cfg(not(windows))]
pub fn mmcss_games_this_thread(_name: &str) {}
#[cfg(not(windows))]
pub fn foreground_is_fullscreen() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_classes_are_not_games() {
        assert!(is_shell_class("Progman"));
        assert!(is_shell_class("WorkerW"));
        assert!(!is_shell_class("UnrealWindow"));
    }

    #[test]
    fn game_priority_toggle() {
        let before = game_priority();
        set_game_priority(false);
        assert!(!game_priority());
        set_game_priority(before);
    }
}
