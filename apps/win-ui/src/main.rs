#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! RemoteView - giao diện Windows (host) cho ứng dụng chia sẻ màn hình độ trễ thấp.

mod app;
mod bench;
mod config;
mod control;
#[cfg_attr(not(windows), allow(dead_code))]
mod driver;
mod host;
mod job;
mod logexport;
mod service;
mod tray;
mod update;
mod util;

fn main() -> eframe::Result {
    // Single-executable layout: the host engine runs as this same exe in worker
    // mode (JSON lines on stdin/stdout), so no separate rv-host.exe is shipped.
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some(host::WORKER_FLAG) => {
            let code = rv_host_win::engine::run_cli(args.collect());
            std::process::exit(code);
        }
        // Lightweight user-token + TokenUIAccess=1 input helper spawned by LocalSystem worker
        // on the Default desktop when LocalSystem injection is denied (0x80070005 / SendInput 0).
        Some(rv_host_win::input::INPUT_HELPER_FLAG) => {
            std::process::exit(rv_host_win::input::run_input_helper());
        }
        // Elevated helper mode (started by the GUI through UAC): install SudoVDA from <dir>.
        Some(driver::INSTALL_VDD_FLAG) => std::process::exit(install_vdd_main(args.next())),
        // Elevated: SudoVDA (+ the RemoteView service, so the lock screen can be shown/controlled).
        Some(service::INSTALL_ALL_FLAG) => std::process::exit(service::install_all_main(args.next())),
        Some(service::UNINSTALL_SERVICE_FLAG) => std::process::exit(service::uninstall_main()),
        // Started by the Windows service manager: runs the host engine as SYSTEM on request.
        Some(service::SERVICE_FLAG) => std::process::exit(service::run_service()),
        _ => {}
    }
    // Prevent launching two GUI instances simultaneously (which would race on USB/SudoVDA/pipe).
    // If another GUI is already open (e.g. minimized to tray), bring it to the foreground and exit.
    // After a self-update the old process may still hold the mutex: wait for it, then retry.
    let after_update = update::wait_for_old_process();
    let mut _single_instance = acquire_gui_single_instance(!after_update);
    if after_update {
        for _ in 0..50 {
            if _single_instance.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            _single_instance = acquire_gui_single_instance(false);
        }
    }
    let _single_instance = match _single_instance {
        Some(g) => g,
        None => std::process::exit(0),
    };
    let dpi_info = rv_host_win::session_state::set_dpi_aware();
    init_logging(&dpi_info);
    if after_update {
        rv_host_win::logfile::write_line("info", "update: khởi động lại bản mới OK");
    }
    let just_updated = update::cleanup_old();
    let demo = std::env::args().any(|a| a == "--demo");
    // Written by the "Tự chạy cùng Windows" registry entry: start minimized and share right away.
    let minimized = std::env::args().any(|a| a == "--minimized");
    if !demo {
        spawn_ui_hang_watchdog();
    }
    let viewport = eframe::egui::ViewportBuilder::default()
        .with_title("RemoteView")
        .with_inner_size([980.0, 680.0])
        .with_min_inner_size([760.0, 560.0])
        .with_icon(eframe::egui::IconData {
            rgba: util::icon_rgba(64),
            width: 64,
            height: 64,
        });
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "RemoteView",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, demo, minimized, just_updated)))),
    )
}

/// Runs inside the user desktop session (bypassing Session 0 Isolation) to verify that
/// RemoteView's main Win32 message loop responds to `WM_NULL` even when minimized to tray.
/// If the UI thread hangs for two consecutive checks (~8s), the process exits so `RemoteViewSvc`
/// relaunches a clean `--minimized` GUI.
#[cfg(windows)]
fn spawn_ui_hang_watchdog() {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, TerminateProcess};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow,
        SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_NULL,
    };

    std::thread::Builder::new()
        .name("rv-ui-watchdog".into())
        .spawn(|| {
            struct FindCtx {
                pid: u32,
                hwnd: Option<HWND>,
            }
            unsafe extern "system" fn find_main_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
                let ctx = &mut *(lparam.0 as *mut FindCtx);
                let mut wpid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut wpid));
                if wpid == ctx.pid {
                    let mut buf = [0u16; 64];
                    let len = GetWindowTextW(hwnd, &mut buf);
                    if len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == "RemoteView" {
                        ctx.hwnd = Some(hwnd);
                        return windows::core::BOOL(0);
                    }
                }
                windows::core::BOOL(1)
            }

            std::thread::sleep(std::time::Duration::from_secs(5));
            let pid = unsafe { GetCurrentProcessId() };
            let mut hung_streak = 0u32;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(4));
                let mut ctx = FindCtx { pid, hwnd: None };
                let _ = unsafe {
                    EnumWindows(Some(find_main_cb), LPARAM(&mut ctx as *mut FindCtx as isize))
                };
                let Some(hwnd) = ctx.hwnd else {
                    hung_streak = 0;
                    continue;
                };
                let mut _res = 0usize;
                let probe = unsafe {
                    SendMessageTimeoutW(
                        hwnd,
                        WM_NULL,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                        3_000,
                        Some(&mut _res),
                    )
                };
                let hung = probe.0 == 0 || unsafe { IsHungAppWindow(hwnd).as_bool() };
                if hung {
                    hung_streak += 1;
                    if hung_streak >= 2 {
                        rv_host_win::logfile::write_line(
                            "error",
                            "ui-watchdog: main RemoteView window unresponsive for ~8s; terminating for service relaunch",
                        );
                        unsafe {
                            let _ = TerminateProcess(GetCurrentProcess(), 1);
                        }
                        break;
                    }
                } else {
                    hung_streak = 0;
                }
            }
        })
        .ok();
}

#[cfg(not(windows))]
fn spawn_ui_hang_watchdog() {}

#[cfg(windows)]
struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
fn acquire_gui_single_instance(focus_existing: bool) -> Option<SingleInstanceGuard> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};
    let name: Vec<u16> = "Local\\RemoteViewGUI_SingleInstance\0".encode_utf16().collect();
    unsafe {
        let Ok(h) = CreateMutexW(None, false, PCWSTR(name.as_ptr())) else {
            return Some(SingleInstanceGuard(windows::Win32::Foundation::HANDLE::default()));
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if !focus_existing {
                let _ = windows::Win32::Foundation::CloseHandle(h);
                return None;
            }
            let title: Vec<u16> = "RemoteView\0".encode_utf16().collect();
            if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) {
                if !hwnd.0.is_null() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            let _ = windows::Win32::Foundation::CloseHandle(h);
            return None;
        }
        Some(SingleInstanceGuard(h))
    }
}

#[cfg(not(windows))]
struct SingleInstanceGuard;

#[cfg(not(windows))]
fn acquire_gui_single_instance(_focus_existing: bool) -> Option<SingleInstanceGuard> {
    Some(SingleInstanceGuard)
}

#[cfg(windows)]
fn install_vdd_main(dir: Option<String>) -> i32 {
    use rv_host_win::logfile::{init, write_line, PREFIX};
    let _ = init(PREFIX);
    let Some(dir) = dir else { return 2 };
    write_line("info", &format!("install-vdd: installing SudoVDA from {dir}"));
    match rv_host_win::sudovda::install(std::path::Path::new(&dir)) {
        Ok(()) => {
            write_line("info", "install-vdd: done");
            0
        }
        Err(e) => {
            write_line("error", &format!("install-vdd: {e}"));
            1
        }
    }
}

#[cfg(not(windows))]
fn install_vdd_main(_dir: Option<String>) -> i32 {
    1
}

/// Starts the log file (`%LOCALAPPDATA%\\RemoteView\\logs\\remoteview-<date-time>.log`) from app
/// start and records the environment (version, commit, OS, GPUs, outputs).
fn init_logging(dpi_info: &str) {
    use rv_host_win::logfile::{init, write_line, PREFIX};
    let path = init(PREFIX);
    std::panic::set_hook(Box::new(|info| write_line("error", &format!("PANIC: {info}"))));
    for l in rv_host_win::sysinfo::header_lines("RemoteView GUI") {
        write_line("info", &l);
    }
    write_line("info", &format!("build sha: {}", update::BUILD_SHA));
    if !dpi_info.is_empty() {
        write_line("info", dpi_info);
    }
    match &path {
        Some(p) => write_line("info", &format!("log file: {}", p.display())),
        None => eprintln!("cannot create a log file in {}", rv_host_win::logfile::logs_dir().display()),
    }
    // GPU / output enumeration can take a moment: do it off the UI thread.
    std::thread::spawn(|| {
        for l in rv_host_win::sysinfo::startup_report("RemoteView GUI").into_iter().skip(3) {
            write_line("info", &l);
        }
    });
}
