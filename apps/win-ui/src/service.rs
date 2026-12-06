//! RemoteView Windows service (`RemoteView.exe --service`, service name `RemoteViewSvc`).
//!
//! Why: only a LocalSystem process inside the user's console session may open the Winlogon desktop
//! (lock screen / sign-in / UAC), duplicate it and `SendInput` into it. The service therefore
//! launches *its own exe* as `--host-worker` with a SYSTEM token moved to the active console
//! session and relays the worker's JSON lines over the named pipe `\\.\pipe\RemoteViewSvc`
//! (protocol: `crates/host-win/CONTROL_PROTOCOL.md`, pure parts: `rv_host_win::service_proto`).
//!
//! This module also holds the pipe *client* used by the GUI (`host.rs`) and the elevated
//! install / uninstall helpers (`--install-all`, `--uninstall-service`).

/// `RemoteView.exe --service`: run as the Windows service.
pub const SERVICE_FLAG: &str = "--service";
/// `RemoteView.exe --install-all <dir|->`: elevated; install SudoVDA from `<dir>` (unless `-`),
/// create / update the service and start it.
pub const INSTALL_ALL_FLAG: &str = "--install-all";
/// `RemoteView.exe --uninstall-service`: elevated; stop and delete the service.
pub const UNINSTALL_SERVICE_FLAG: &str = "--uninstall-service";

/// Quotes one command-line argument for `CreateProcess` (MSVCRT rules).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// Where the service runs from: `%ProgramFiles%\RemoteView\RemoteViewSvc.exe`. Program Files is not
/// writable by standard users, so a user cannot swap the binary that runs as SYSTEM.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn service_exe_path() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Program Files"));
    base.join("RemoteView").join("RemoteViewSvc.exe")
}

/// Expected service binary path line for `exe`: `"<exe>" --service` (quoted when needed).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn expected_bin_path(exe: &std::path::Path) -> String {
    format!("{} {SERVICE_FLAG}", quote_arg(&exe.to_string_lossy()))
}

/// True when a service's `lpBinaryPathName` points to `exe` with `--service` (case-insensitive).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn bin_path_matches(configured: &str, exe: &std::path::Path) -> bool {
    let trimmed = configured.trim();
    if trimmed.eq_ignore_ascii_case(&expected_bin_path(exe)) {
        return true;
    }
    let exe_str = exe.to_string_lossy();
    let alt_quoted = format!("\"{exe_str}\" {SERVICE_FLAG}");
    let alt_unquoted = format!("{exe_str} {SERVICE_FLAG}");
    trimmed.eq_ignore_ascii_case(&alt_quoted) || trimmed.eq_ignore_ascii_case(&alt_unquoted)
}

/// Snapshot of Windows system prerequisites checked at startup (GUI & service).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct PreflightStatus {
    pub service_installed: bool,
    pub service_running: bool,
    pub service_in_program_files: bool,
    pub firewall_ok: bool,
    pub vdd_ok: bool,
    pub sas_policy_ok: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl PreflightStatus {
    /// True when initial elevated setup (1-time UAC) is needed to install/move the service.
    pub fn needs_uac_setup(&self) -> bool {
        !self.service_installed || !self.service_in_program_files
    }

    pub fn summary(&self) -> String {
        format!(
            "svc_installed={} svc_running={} svc_progfiles={} firewall_47800={} vdd={} sas_policy={}",
            self.service_installed,
            self.service_running,
            self.service_in_program_files,
            self.firewall_ok,
            self.vdd_ok,
            self.sas_policy_ok
        )
    }
}

/// Worker watchdog timeout: if `--host-worker` emits no stdout/heartbeat for this long while
/// still running, the supervisor treats it as hung, kills its Job Object, and respawns it.
#[cfg_attr(not(windows), allow(dead_code))]
pub const WORKER_HANG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg_attr(not(windows), allow(dead_code))]
pub fn worker_hung(elapsed_since_activity: std::time::Duration, timeout: std::time::Duration) -> bool {
    elapsed_since_activity >= timeout
}

/// Pure decision helper for `gui_watchdog_loop`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn should_relaunch_gui(
    has_console_user: bool,
    update_in_progress: bool,
    install_hold: bool,
    user_quit: bool,
    gui_running: bool,
) -> bool {
    has_console_user && !update_in_progress && !install_hold && !user_quit && !gui_running
}

#[cfg_attr(not(windows), allow(dead_code))]
fn gui_state_dir() -> Option<std::path::PathBuf> {
    rv_host_win::control::shared_data_dir().map(|d| d.join("gui"))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn gui_exe_record_path() -> Option<std::path::PathBuf> {
    gui_state_dir().map(|d| d.join("gui_exe_path.txt"))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn gui_user_quit_path() -> Option<std::path::PathBuf> {
    gui_state_dir().map(|d| d.join("gui_user_quit"))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn gui_updating_path() -> Option<std::path::PathBuf> {
    gui_state_dir().map(|d| d.join("gui_updating"))
}

/// Called by the GUI on normal startup: clears quit/updating markers and records its real
/// executable path (ignoring transient `.old` rename binaries) for `gui_watchdog_loop`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn record_gui_started() {
    if let Some(q) = gui_user_quit_path() {
        let _ = std::fs::remove_file(q);
    }
    if let Some(u) = gui_updating_path() {
        let _ = std::fs::remove_file(u);
    }
    if let (Ok(exe), Some(p)) = (std::env::current_exe(), gui_exe_record_path()) {
        let is_old = exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().contains(".old"));
        if !is_old {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(p, exe.to_string_lossy().as_bytes());
        }
    }
}

/// Marks a brief self-update grace window so `gui_watchdog_loop` does not race with
/// the GUI's own `replace_self` + `relaunch`. Cleared on startup by `record_gui_started`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn mark_gui_updating() {
    if let Some(u) = gui_updating_path() {
        if let Some(parent) = u.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(u, b"1");
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn gui_update_in_progress() -> bool {
    let Some(u) = gui_updating_path() else { return false };
    let Ok(meta) = std::fs::metadata(&u) else { return false };
    let Ok(mtime) = meta.modified() else { return false };
    mtime.elapsed().is_ok_and(|age| age < std::time::Duration::from_secs(25))
}

/// Called when the user explicitly selects "Thoát hoàn toàn" in the GUI/tray so the
/// service's GUI watchdog respects the user's intent and does not relaunch it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn mark_gui_user_quit() {
    if let Some(q) = gui_user_quit_path() {
        if let Some(parent) = q.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(q, b"1");
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub use stub::*;

#[cfg(not(windows))]
mod stub {
    use rv_host_win::service_proto::{ChanReader, ChanWriter};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    pub struct PipeConn {
        pub reader: ChanReader,
        pub writer: ChanWriter,
        pub close: Arc<AtomicBool>,
        pub done: Arc<AtomicBool>,
    }
    pub fn connect() -> std::io::Result<PipeConn> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub fn run_service() -> i32 {
        1
    }
    pub fn install_all_main(_dir: Option<String>) -> i32 {
        1
    }
    pub fn uninstall_main() -> i32 {
        1
    }
    #[allow(dead_code)]
    pub fn service_installed() -> bool {
        false
    }
    #[allow(dead_code)]
    pub fn service_bin_matches_current_exe() -> Option<bool> {
        None
    }
    #[allow(dead_code)]
    pub fn service_needs_repoint() -> bool {
        false
    }
    #[allow(dead_code)]
    pub fn preflight_check() -> super::PreflightStatus {
        super::PreflightStatus {
            service_installed: false,
            service_running: false,
            service_in_program_files: false,
            firewall_ok: false,
            vdd_ok: false,
            sas_policy_ok: false,
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::quote_arg;
    use rv_host_win::control::{status_json, State};
    use rv_host_win::logfile::write_line;
    use rv_host_win::service_proto::*;
    use std::ffi::c_void;
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::windows::io::FromRawHandle;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::*;
    use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows::Win32::Security::*;
    use windows::Win32::Storage::FileSystem::*;
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Pipes::*;
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows::Win32::System::Services::*;
    use windows::Win32::System::Threading::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn code(e: &windows::core::Error) -> u32 {
        e.code().0 as u32 & 0xFFFF
    }

    fn log(level: &str, m: &str) {
        write_line(level, &format!("service: {m}"));
    }

    // ----------------------------------------------------------------------
    // pipe I/O (one thread per pipe end, polling: see `RawPipe`)
    // ----------------------------------------------------------------------

    struct WinPipe(HANDLE);
    // SAFETY: a pipe handle may be used from any thread; each WinPipe is used by one thread.
    unsafe impl Send for WinPipe {}

    fn pipe_err(e: windows::core::Error) -> io::Error {
        match code(&e) {
            109 | 232 | 233 | 1236 => io::ErrorKind::BrokenPipe.into(), // broken / closing / not connected / aborted
            _ => io::Error::other(e.to_string()),
        }
    }

    impl RawPipe for WinPipe {
        fn available(&mut self) -> io::Result<usize> {
            let mut avail = 0u32;
            // SAFETY: valid handle, out pointer lives for the call.
            unsafe { PeekNamedPipe(self.0, None, 0, None, Some(&mut avail), None) }.map_err(pipe_err)?;
            Ok(avail as usize)
        }
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut n = 0u32;
            // SAFETY: as above.
            unsafe { ReadFile(self.0, Some(buf), Some(&mut n), None) }.map_err(pipe_err)?;
            Ok(n as usize)
        }
        fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            let mut off = 0;
            while off < data.len() {
                let mut n = 0u32;
                // SAFETY: as above.
                unsafe { WriteFile(self.0, Some(&data[off..]), Some(&mut n), None) }.map_err(pipe_err)?;
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                off += n as usize;
            }
            Ok(())
        }
    }

    // ----------------------------------------------------------------------
    // GUI side: pipe client
    // ----------------------------------------------------------------------

    /// A connected service pipe, seen through channels (the I/O thread owns the handle).
    pub struct PipeConn {
        pub reader: ChanReader,
        pub writer: ChanWriter,
        /// Set to drop the connection (the service then stops the worker).
        pub close: Arc<AtomicBool>,
        /// Set by the I/O thread when the pipe is gone.
        pub done: Arc<AtomicBool>,
    }

    /// Connects to the service pipe. `NotFound` = service not running; other errors = unusable
    /// (busy for ~2 s, access denied, ...): the caller falls back to a child process.
    pub fn connect() -> io::Result<PipeConn> {
        let name = wide(PIPE_NAME);
        let deadline = Instant::now() + Duration::from_secs(2);
        let h = loop {
            // SAFETY: `name` is NUL-terminated and outlives the call.
            let r = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            };
            match r {
                Ok(h) => break h,
                Err(e) if code(&e) == ERROR_PIPE_BUSY.0 && Instant::now() < deadline => {
                    // SAFETY: as above.
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), 300) };
                }
                Err(e) if code(&e) == ERROR_FILE_NOT_FOUND.0 => return Err(io::ErrorKind::NotFound.into()),
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
        };
        let (otx, orx) = channel::<Vec<u8>>();
        let (itx, irx) = channel::<Vec<u8>>();
        let (close, done) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (c2, d2) = (close.clone(), done.clone());
        let mut pipe = WinPipe(h);
        thread::spawn(move || {
            let _ = pump(&mut pipe, &orx, &itx, &c2);
            d2.store(true, Ordering::SeqCst);
            // SAFETY: we own the handle; nothing uses it after the pump ended.
            unsafe {
                let _ = CloseHandle(pipe.0);
            }
        });
        Ok(PipeConn { reader: ChanReader::new(irx), writer: ChanWriter(otx), close, done })
    }

    // ----------------------------------------------------------------------
    // ----------------------------------------------------------------------
    // service side (Always-On Boot Daemon — starts worker at Winlogon without GUI)
    // ----------------------------------------------------------------------

    static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    static SESSION_CHANGED: AtomicBool = AtomicBool::new(false);
    static POWER_RESUMED: AtomicBool = AtomicBool::new(false);

    const PBT_APMRESUMESUSPEND: u32 = 0x0007;
    const PBT_APMRESUMEAUTOMATIC: u32 = 0x0012;

    fn service_config_path() -> Option<std::path::PathBuf> {
        rv_host_win::control::shared_data_dir().map(|d| d.join("service_config.json"))
    }

    fn load_boot_config() -> (ServiceBootConfig, &'static str) {
        service_config_path()
            .map(|p| ServiceBootConfig::load_with_source(&p))
            .unwrap_or_else(|| (ServiceBootConfig::default(), "default_boot_args (no ProgramData)"))
    }

    /// Persists the live worker args as the boot config (`service_config.json`): the single source of
    /// truth for every worker the service starts, whoever (boot / GUI) triggered it.
    fn persist_live_args(args: &[String]) {
        save_boot_config(true, args);
    }

    fn save_boot_config(enabled: bool, args: &[String]) {
        if let Some(p) = service_config_path() {
            // The boot daemon exists for the plug-in-USB-at-power-on case: a GUI session that
            // happened to run LAN-only must not turn the next boot into a LAN-only daemon.
            let keep_old_args = !args.iter().any(|a| a == "--usb" || a == "--both") && p.exists();
            let args = if keep_old_args { ServiceBootConfig::load_from(&p).args } else { args.to_vec() };
            let cfg = ServiceBootConfig { enabled, args };
            let _ = cfg.save_to(&p);
        }
    }

    /// Calls `sas.dll!SendSAS(FALSE)` directly from Session 0 (`RemoteViewSvc`),
    /// which is Microsoft's supported context for Software SAS (Ctrl+Alt+Del).
    fn send_sas_session0() {
        use std::sync::OnceLock;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
        type SendSasFn = unsafe extern "system" fn(windows::core::BOOL);
        static FN: OnceLock<Option<SendSasFn>> = OnceLock::new();
        let f = *FN.get_or_init(|| unsafe {
            let lib = wide("sas.dll");
            let Ok(h) = LoadLibraryExW(PCWSTR(lib.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
                log("warn", "SendSAS: failed to load sas.dll from System32");
                return None;
            };
            let Some(p) = GetProcAddress(h, windows::core::s!("SendSAS")) else {
                log("warn", "SendSAS: symbol not found in sas.dll");
                return None;
            };
            Some(std::mem::transmute::<*const c_void, SendSasFn>(p as *const c_void))
        });
        if let Some(send_sas) = f {
            log("info", "SendSAS(FALSE) invoked from Session 0");
            // SAFETY: resolved `VOID WINAPI SendSAS(BOOL AsUser)` from System32\sas.dll.
            unsafe { send_sas(windows::core::BOOL(0)) };
        }
    }

    struct DaemonState {
        desired_enabled: bool,
        desired_args: Vec<String>,
        active_args: Vec<String>,
        active_session: Option<u32>,
        worker_running: bool,
        restart_requested: bool,
        worker_stdin: Option<std::fs::File>,
        cache: EventCache,
        client_id: u64,
        client_tx: Option<std::sync::mpsc::Sender<Vec<u8>>>,
        /// Bumped for every spawned worker; a stale reader thread (worker already gone) must not
        /// feed its leftover lines into the cache / GUI of the next worker.
        worker_gen: u64,
        /// Set while the service reinstalls the display driver: the worker is stopped and not
        /// respawned until the install finished.
        install_hold: bool,
        /// Where `desired_args` came from (logged with the effective settings at every worker start).
        args_source: &'static str,
    }

    impl DaemonState {
        fn new(cfg: ServiceBootConfig, args_source: &'static str) -> Self {
            Self {
                args_source,
                desired_enabled: cfg.enabled,
                desired_args: cfg.args,
                active_args: Vec::new(),
                active_session: None,
                worker_running: false,
                restart_requested: false,
                worker_stdin: None,
                cache: EventCache::default(),
                client_id: 0,
                client_tx: None,
                worker_gen: 0,
                install_hold: false,
            }
        }
    }

    fn init_service_log() {
        if let Some(dir) = rv_host_win::logfile::shared_logs_dir() {
            if rv_host_win::logfile::init_in(&dir, "remoteview-service").is_some() {
                return;
            }
        }
        let _ = rv_host_win::logfile::init("remoteview-service");
    }

    fn report(state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, wait_hint: u32) {
        let h = SERVICE_STATUS_HANDLE(STATUS_HANDLE.load(Ordering::SeqCst) as *mut c_void);
        if h.is_invalid() {
            return;
        }
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint,
        };
        // SAFETY: valid status handle + struct.
        let _ = unsafe { SetServiceStatus(h, &st) };
    }

    /// Entry of `RemoteView.exe --service`: hands the thread to the service control manager.
    pub fn run_service() -> i32 {
        init_service_log();
        log("info", &format!("start (pid {})", std::process::id()));
        let mut name = wide(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
            SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR::null(), lpServiceProc: None },
        ];
        // SAFETY: the table is NULL-terminated and outlives the (blocking) call.
        match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
            Ok(()) => 0,
            Err(e) => {
                log("error", &format!("StartServiceCtrlDispatcher: {e} (run it through the service manager, not by hand)"));
                1
            }
        }
    }

    unsafe extern "system" fn ctrl_handler(ctrl: u32, ev: u32, _data: *mut c_void, _ctx: *mut c_void) -> u32 {
        match ctrl {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                log("info", "stop requested");
                STOP.store(true, Ordering::SeqCst);
                report(SERVICE_STOP_PENDING, 0, 10_000);
                wake_acceptor();
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                log("info", &format!("session change event={ev}"));
                SESSION_CHANGED.store(true, Ordering::SeqCst);
                0
            }
            SERVICE_CONTROL_POWEREVENT => {
                if ev == PBT_APMRESUMEAUTOMATIC || ev == PBT_APMRESUMESUSPEND {
                    log("info", &format!("power resume event={ev}"));
                    POWER_RESUMED.store(true, Ordering::SeqCst);
                }
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let name = wide(SERVICE_NAME);
        // SAFETY: valid NUL-terminated name, handler has the required signature.
        match unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(ctrl_handler), None) } {
            Ok(h) => STATUS_HANDLE.store(h.0 as usize, Ordering::SeqCst),
            Err(e) => {
                log("error", &format!("RegisterServiceCtrlHandlerEx: {e}"));
                return;
            }
        }
        report(SERVICE_START_PENDING, 0, 5_000);
        ensure_gui_dir_acl();
        enable_software_sas();
        ensure_firewall_rules();
        log("info", &format!("preflight: {}", preflight_check().summary()));
        let accepted = SERVICE_ACCEPT_STOP
            | SERVICE_ACCEPT_SHUTDOWN
            | SERVICE_ACCEPT_SESSIONCHANGE
            | SERVICE_ACCEPT_POWEREVENT;
        report(SERVICE_RUNNING, accepted, 0);

        let (boot_cfg, boot_source) = load_boot_config();
        // A "Thoát hoàn toàn" from a previous session must not stop the GUI from coming back after
        // the next boot / service start (the marker used to survive reboots forever).
        if let Some(q) = super::gui_user_quit_path() {
            let _ = std::fs::remove_file(q);
        }
        log(
            "info",
            &format!(
                "running always-on daemon, pipe {PIPE_NAME}, boot_enabled={}, source={boot_source}, args={}",
                boot_cfg.enabled,
                boot_cfg.args.join(" ")
            ),
        );
        let daemon = Arc::new(std::sync::Mutex::new(DaemonState::new(boot_cfg, boot_source)));
        let sup_daemon = daemon.clone();
        let supervisor = thread::spawn(move || {
            // A panic must never leave `worker_running = true` with no supervisor behind it (every
            // GUI request would then wait for a worker that never comes): restart the loop.
            while !STOP.load(Ordering::SeqCst) {
                let d = sup_daemon.clone();
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || supervise_worker(d)));
                if r.is_err() {
                    log("error", "supervisor panicked; restarting supervisor loop");
                    let mut g = sup_daemon.lock().unwrap_or_else(|e| e.into_inner());
                    g.worker_running = false;
                    g.worker_stdin = None;
                    g.active_session = None;
                    drop(g);
                    thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let exe_daemon = daemon.clone();
        let exe_watch = thread::spawn(move || exe_change_watcher(exe_daemon));
        // Detached on purpose: a long download must never delay service stop.
        let maint_daemon = daemon.clone();
        thread::spawn(move || maintenance_loop(maint_daemon));
        let gui_daemon = daemon.clone();
        thread::spawn(move || gui_watchdog_loop(gui_daemon));
        serve(daemon);
        STOP.store(true, Ordering::SeqCst);
        // Bounded so a wedged supervisor can never keep the service in STOP_PENDING (which would
        // also make "Cập nhật dịch vụ" unable to restart it).
        {
            let t0 = Instant::now();
            while !supervisor.is_finished() && t0.elapsed() < Duration::from_secs(8) {
                thread::sleep(Duration::from_millis(100));
            }
            if supervisor.is_finished() {
                let _ = supervisor.join();
            } else {
                log("warn", "supervisor did not finish within 8 s; stopping anyway");
            }
        }
        let _ = exe_watch.join();
        log("info", "stopped");
        report(SERVICE_STOPPED, 0, 0);
    }

    // ------------------------------------------------------------------
    // SYSTEM-side maintenance: driver reinstall + self-update (no UAC)
    // ------------------------------------------------------------------

    static DRIVER_JOB: AtomicBool = AtomicBool::new(false);
    static UPDATE_JOB: AtomicBool = AtomicBool::new(false);
    /// Periodic update check interval (like TeamViewer).
    const UPDATE_EVERY: Duration = Duration::from_secs(6 * 3600);

    /// Shows `msg` in the attached GUI's log (and the service log).
    fn note_gui(daemon: &Arc<std::sync::Mutex<DaemonState>>, level: rv_host_win::control::Level, msg: &str) {
        log(level.as_str(), msg);
        let mut l = rv_host_win::control::log_json(level, msg).to_string();
        l.push('\n');
        let g = daemon.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = g.client_tx.as_ref() {
            let _ = tx.send(l.into_bytes());
        }
    }

    fn handle_service_op(daemon: Arc<std::sync::Mutex<DaemonState>>, op: ServiceOp) {
        thread::spawn(move || match op {
            ServiceOp::ReinstallDriver { build } => {
                reinstall_driver_job(&daemon);
                if let Some(b) = build {
                    update_job(&daemon, Some(&b));
                }
            }
            ServiceOp::UpdateService { build } => update_job(&daemon, build.as_deref()),
        });
    }

    /// Stops the worker, extracts the driver embedded in this exe into Program Files (not
    /// user-writable), removes leftover monitors, reinstalls SudoVDA as SYSTEM and lets the
    /// supervisor respawn the worker (its monitor is rebuilt from the next client Hello).
    fn reinstall_driver_job(daemon: &Arc<std::sync::Mutex<DaemonState>>) {
        use rv_host_win::control::Level;
        if DRIVER_JOB.swap(true, Ordering::SeqCst) {
            return;
        }
        note_gui(daemon, Level::Info, "vdd: dịch vụ (SYSTEM) cài lại driver màn hình ảo, không cần UAC…");
        {
            let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
            g.install_hold = true;
            g.restart_requested = true;
        }
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(12) && daemon.lock().unwrap_or_else(|e| e.into_inner()).worker_running {
            thread::sleep(Duration::from_millis(100));
        }
        let dir = super::service_exe_path().with_file_name("sudovda");
        let r = crate::driver::extract_embedded_vdd(&dir).and_then(|()| {
            let removed = rv_host_win::sudovda::remove_leftover_monitors();
            log("info", &format!("vdd: dọn màn hình ảo cũ ({})", if removed { "đã gỡ" } else { "không có" }));
            rv_host_win::sudovda::install(&dir)
        });
        match r {
            Ok(()) => note_gui(daemon, Level::Info, "vdd: đã cài lại driver màn hình ảo; host sẽ tạo lại màn hình theo thiết bị"),
            Err(e) => note_gui(daemon, Level::Error, &format!("vdd: dịch vụ cài lại driver thất bại: {e}")),
        }
        {
            let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
            g.install_hold = false;
            g.restart_requested = true;
        }
        DRIVER_JOB.store(false, Ordering::SeqCst);
    }

    /// Stops any active `--host-worker` and waits briefly for it to exit before `std::process::exit(1)`
    /// so SCM restarts the service without leaving an orphaned worker process.
    fn stop_worker_before_exit(daemon: &Arc<std::sync::Mutex<DaemonState>>) -> ! {
        {
            let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
            g.install_hold = true;
            g.desired_enabled = false;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let gone = daemon.lock().unwrap_or_else(|e| e.into_inner()).active_session.is_none();
            if gone {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        std::process::exit(1);
    }

    /// Self-update from the GitHub release (see `update::service_update`); restarts through the SCM
    /// failure action when a new exe was put in place.
    fn update_job(daemon: &Arc<std::sync::Mutex<DaemonState>>, gui_sha: Option<&str>) {
        use rv_host_win::control::Level;
        if UPDATE_JOB.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = std::env::current_exe().unwrap_or_default();
        note_gui(
            daemon,
            Level::Info,
            &format!(
                "update dịch vụ: bắt đầu kiểm tra (dịch vụ {}, GUI {})",
                &crate::update::BUILD_SHA[..crate::update::BUILD_SHA.len().min(7)],
                gui_sha.map_or("?", |g| &g[..g.len().min(7)])
            ),
        );
        let result = if !me.to_string_lossy().eq_ignore_ascii_case(&super::service_exe_path().to_string_lossy()) {
            Ok(crate::update::SvcUpdate::Skipped("dịch vụ chưa chạy từ Program Files (cần cài lại dịch vụ một lần)".into()))
        } else {
            crate::update::service_update(&me, gui_sha)
        };
        match result {
            Ok(crate::update::SvcUpdate::UpToDate) => note_gui(daemon, Level::Info, "update dịch vụ: đã là bản mới nhất"),
            Ok(crate::update::SvcUpdate::Skipped(why)) => note_gui(daemon, Level::Info, &format!("update dịch vụ: bỏ qua ({why})")),
            Ok(crate::update::SvcUpdate::Updated(sha)) => {
                note_gui(daemon, Level::Warn, &format!("update dịch vụ: đã cài bản {sha} (SHA-256 khớp), dịch vụ tự khởi động lại"));
                thread::sleep(Duration::from_secs(1));
                // Non-zero exit while RUNNING => SCM failure action restarts the new exe.
                stop_worker_before_exit(daemon);
            }
            Err(e) => note_gui(daemon, Level::Warn, &format!("update dịch vụ: thất bại ({e})")),
        }
        UPDATE_JOB.store(false, Ordering::SeqCst);
    }

    /// Checks the release every 6 h (first time 2 min after start); applies only when no GUI is attached.
    fn maintenance_loop(daemon: Arc<std::sync::Mutex<DaemonState>>) {
        let mut next = Instant::now() + Duration::from_secs(120);
        while !STOP.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_secs(1));
            if Instant::now() < next {
                continue;
            }
            next = Instant::now() + UPDATE_EVERY;
            let idle = daemon.lock().unwrap_or_else(|e| e.into_inner()).client_tx.is_none();
            if idle {
                log("info", "update: kiểm tra định kỳ bản mới của dịch vụ");
                update_job(&daemon, None);
            }
        }
    }

    /// Self-update without UAC: `update.rs` swaps `RemoteView.exe` while this (old) service process
    /// keeps running the renamed old image. When the exe on disk changes (size / mtime) and stays
    /// stable for a few seconds, exit with a failure code while RUNNING: the SCM failure actions set
    /// up by `install_service` (restart after 2 s) then bring up the new binary, and the new daemon
    /// spawns workers from the new exe. Also keeps GUI and daemon from running mismatched versions.
    fn exe_change_watcher(daemon: Arc<std::sync::Mutex<DaemonState>>) {
        let Ok(exe) = std::env::current_exe() else { return };
        let stamp = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()));
        let Some(initial) = stamp(&exe) else { return };
        let mut changed_since: Option<Instant> = None;
        while !STOP.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(500));
            match stamp(&exe) {
                Some(cur) if cur != initial => {
                    let t = *changed_since.get_or_insert_with(Instant::now);
                    if t.elapsed() >= Duration::from_secs(5) {
                        log("warn", "service exe on disk changed (self-update): stopping worker and exiting so the SCM restarts the new version");
                        stop_worker_before_exit(&daemon);
                    }
                }
                _ => changed_since = None,
            }
        }
    }

    /// Autonomous supervisor: keeps a single `--host-worker` alive in the active console
    /// session starting right at Windows boot (Winlogon) — even before any user logs in
    /// or opens the GUI — and respawns it if the console Session ID changes or after crashes.
    fn supervise_worker(daemon: Arc<std::sync::Mutex<DaemonState>>) {
        let mut backoff = Duration::from_secs(1);
        while !STOP.load(Ordering::SeqCst) {
            let (enabled, args, args_source) = {
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.restart_requested = false;
                (g.desired_enabled && !g.install_hold, g.desired_args.clone(), g.args_source)
            };
            if !enabled {
                thread::sleep(Duration::from_millis(200));
                continue;
            }
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            if session == 0xFFFF_FFFF || session == 0 {
                // Early boot before Session 1 Winlogon is ready.
                thread::sleep(Duration::from_millis(500));
                continue;
            }

            log("info", &format!("spawn worker in console session {session}, args: {}", args.join(" ")));
            log(
                "info",
                &format!(
                    "settings: {} source={args_source}",
                    rv_host_win::service_proto::LiveSettings::from_args(&args).describe()
                ),
            );
            let mut worker = match spawn_worker(&args, session) {
                Ok(w) => w,
                Err(m) => {
                    log("warn", &format!("spawn_worker failed (session {session}): {m}; retrying in {:?}", backoff));
                    let until = Instant::now() + backoff;
                    while Instant::now() < until && !STOP.load(Ordering::SeqCst) {
                        if SESSION_CHANGED.swap(false, Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(150));
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            };
            let started = Instant::now();
            log("info", &format!("worker pid {} started in console session {session}", worker.pid));
            let (Some(stdin), Some(stdout)) = (worker.stdin.take(), worker.stdout.take()) else {
                log("error", &format!("worker pid {}: missing stdin/stdout handles", worker.pid));
                worker.kill();
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            let my_gen = {
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.worker_gen = g.worker_gen.wrapping_add(1);
                g.worker_gen
            };
            {
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.active_args = args.clone();
                g.active_session = Some(session);
                g.worker_running = true;
                g.worker_stdin = Some(stdin);
                g.cache.clear();
            }

            let last_activity_ms = Arc::new(AtomicU64::new(mono_ms()));
            let reader_activity = last_activity_ms.clone();
            let reader_daemon = daemon.clone();
            let reader = thread::spawn(move || {
                let mut br = BufReader::new(stdout);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match br.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            reader_activity.store(mono_ms(), Ordering::Relaxed);
                            if let Ok(s) = std::str::from_utf8(&line) {
                                let trimmed = s.trim();
                                if trimmed.contains("\"heartbeat\"")
                                    && serde_json::from_str::<serde_json::Value>(trimmed)
                                        .ok()
                                        .and_then(|v| v.get("event").and_then(|e| e.as_str()).map(|e| e == "heartbeat"))
                                        == Some(true)
                                {
                                    continue;
                                }
                                if trimmed.contains("\"sas_req\"")
                                    && serde_json::from_str::<serde_json::Value>(trimmed)
                                        .ok()
                                        .and_then(|v| v.get("event").and_then(|e| e.as_str()).map(|e| e == "sas_req"))
                                        == Some(true)
                                {
                                    send_sas_session0();
                                    continue;
                                }
                            }
                            let mut g = reader_daemon.lock().unwrap_or_else(|e| e.into_inner());
                            if g.worker_gen != my_gen {
                                break; // stale reader of a worker that is already gone
                            }
                            g.cache.record(&line);
                            if let Some(tx) = g.client_tx.as_ref() {
                                if tx.send(line.clone()).is_err() {
                                    g.client_tx = None;
                                }
                            } else if let Ok(s) = std::str::from_utf8(&line) {
                                // No GUI attached (e.g. Winlogon boot): persist worker log/status lines
                                // into the shared service log so diagnostics are never lost.
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(s.trim()) {
                                    match v.get("event").and_then(|e| e.as_str()) {
                                        Some("log") => {
                                            let lvl = v.get("level").and_then(|x| x.as_str()).unwrap_or("info");
                                            let msg = v.get("msg").and_then(|x| x.as_str()).unwrap_or("");
                                            write_line(lvl, &format!("worker: {msg}"));
                                        }
                                        Some("status") => {
                                            let st = v.get("state").and_then(|x| x.as_str()).unwrap_or("");
                                            let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("");
                                            write_line("info", &format!("worker status={st}: {msg}"));
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
            });

            // Supervise running worker until it exits, session ID changes, wake/reconfig happens, or STOP.
            let mut intentional_stop = false;
            let mut prev_tick_ms = mono_ms();
            // Clear any duplicate PBT_APMRESUME* that arrived during spawn of this worker.
            let _ = POWER_RESUMED.swap(false, Ordering::SeqCst);
            while !STOP.load(Ordering::SeqCst) && worker.running() {
                let now_ms = mono_ms();
                let tick_gap_ms = now_ms.saturating_sub(prev_tick_ms);
                prev_tick_ms = now_ms;
                // Windows advances monotonic timers across OS sleep; a >5 s jump in a 200 ms loop
                // means the PC just woke from sleep — reset watchdog activity instead of false hang-kill.
                let woke_by_jump = tick_gap_ms > 5_000;
                if woke_by_jump {
                    last_activity_ms.store(now_ms, Ordering::Relaxed);
                    log(
                        "info",
                        &format!(
                            "watchdog: detected {}s clock jump (sleep/wake); resetting watchdog timer",
                            tick_gap_ms / 1000
                        ),
                    );
                }
                let cur_session = unsafe { WTSGetActiveConsoleSessionId() };
                let session_moved = cur_session != 0xFFFF_FFFF && cur_session != 0 && cur_session != session;
                // Debounce Windows' back-to-back PBT_APMRESUMEAUTOMATIC + PBT_APMRESUMESUSPEND pair:
                // if this worker was just spawned (< 3 s ago), absorb the duplicate resume event.
                let raw_power_woke = POWER_RESUMED.swap(false, Ordering::SeqCst);
                let power_woke = if (raw_power_woke || woke_by_jump) && started.elapsed() >= Duration::from_secs(3) {
                    true
                } else {
                    if raw_power_woke {
                        log("info", "service: ignoring duplicate power-resume event within 3 s debounce window");
                        last_activity_ms.store(now_ms, Ordering::Relaxed);
                    }
                    false
                };
                let _ = SESSION_CHANGED.swap(false, Ordering::SeqCst);
                let (want_stop, reason) = {
                    let g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                    if !g.desired_enabled {
                        (true, "sharing disabled")
                    } else if g.install_hold {
                        (true, "driver reinstall")
                    } else if g.restart_requested {
                        (true, "reconfigure requested")
                    } else if session_moved {
                        (true, "console session changed")
                    } else if power_woke {
                        (true, "system resumed from sleep")
                    } else {
                        (false, "")
                    }
                };
                if want_stop {
                    intentional_stop = true;
                    log("info", &format!("stopping worker pid {} ({reason})", worker.pid));
                    break;
                }
                let idle_for = Duration::from_millis(
                    now_ms.saturating_sub(last_activity_ms.load(Ordering::Relaxed)),
                );
                if super::worker_hung(idle_for, super::WORKER_HANG_TIMEOUT) {
                    log(
                        "error",
                        &format!(
                            "watchdog: worker pid {} unresponsive for {}s (no heartbeat/stdout); killing and respawning",
                            worker.pid,
                            idle_for.as_secs()
                        ),
                    );
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }

            // Tear down worker cleanly.
            let stdin_opt = {
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.worker_stdin.take()
            };
            if worker.running() {
                if let Some(mut stdin_f) = stdin_opt {
                    // Detached: a worker that is not draining its stdin (stuck in start-up) must
                    // never block the supervisor on a full pipe.
                    thread::spawn(move || {
                        let _ = stdin_f.write_all(b"{\"cmd\":\"stop\"}\n");
                        let _ = stdin_f.flush();
                    });
                }
                if !worker.wait(STOP_GRACE) {
                    log("warn", &format!("worker pid {} did not stop in time: terminating", worker.pid));
                    worker.kill();
                }
            }
            // Bounded: the reader only ends on EOF of the worker's stdout, which a lingering
            // grandchild that inherited the pipe can hold open forever. An unbounded `join()` here
            // froze the supervisor for good (2026-11-30 08:45: no more "worker exited" / "spawn
            // worker" lines, every later GUI request stayed "Đang khởi động").
            {
                let t0 = Instant::now();
                while !reader.is_finished() && t0.elapsed() < Duration::from_secs(3) {
                    thread::sleep(Duration::from_millis(50));
                }
                if reader.is_finished() {
                    let _ = reader.join();
                } else {
                    log("warn", &format!("worker pid {}: stdout reader still open after 3 s; detaching it", worker.pid));
                }
            }
            let code = worker.exit_code();
            log("info", &format!("worker pid {} exited (code={code:?})", worker.pid));
            {
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.worker_running = false;
                g.worker_gen = g.worker_gen.wrapping_add(1);
                g.active_session = None;
                g.worker_stdin = None;
                // Only drop GUI client pipe if sharing was explicitly disabled; on session/power
                // respawn the GUI stays attached seamlessly to receive the new worker's events!
                if !g.desired_enabled || STOP.load(Ordering::SeqCst) {
                    g.client_tx = None;
                }
            }

            if STOP.load(Ordering::SeqCst) {
                break;
            }
            if intentional_stop || started.elapsed() > Duration::from_secs(15) {
                backoff = Duration::from_secs(1);
            } else {
                let until = Instant::now() + backoff;
                while Instant::now() < until && !STOP.load(Ordering::SeqCst) {
                    let wake = {
                        let g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                        g.restart_requested || !g.desired_enabled
                    };
                    if wake {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
    }

    /// Connects (and drops) a dummy client so a blocked `ConnectNamedPipe` returns.
    fn wake_acceptor() {
        if let Ok(c) = connect() {
            c.close.store(true, Ordering::SeqCst);
        }
    }

    fn create_pipe() -> Result<HANDLE, String> {
        let sddl = wide(PIPE_SDDL);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: NUL-terminated SDDL; `sd` receives a LocalAlloc'ed descriptor (freed below).
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None) }
            .map_err(|e| format!("pipe ACL: {e}"))?;
        let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: false.into() };
        let name = wide(PIPE_NAME);
        // One instance only (FIRST_PIPE_INSTANCE stops a squatter, max 1 = one GUI controller at a time).
        // SAFETY: valid name + attributes for the duration of the call.
        let h = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                Some(&sa),
            )
        };
        let err = windows::core::Error::from_thread();
        // SAFETY: the descriptor was allocated by the call above and the pipe keeps its own copy.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        if h.is_invalid() {
            return Err(format!("CreateNamedPipe: {err}"));
        }
        Ok(h)
    }

    fn serve(daemon: Arc<std::sync::Mutex<DaemonState>>) {
        let pipe = match create_pipe() {
            Ok(h) => h,
            Err(e) => {
                log("error", &e);
                return;
            }
        };
        while !STOP.load(Ordering::SeqCst) {
            // SAFETY: valid pipe handle; blocks until a client connects (or wake_acceptor).
            let r = unsafe { ConnectNamedPipe(pipe, None) };
            match r {
                Ok(()) => {}
                Err(e) if code(&e) == ERROR_PIPE_CONNECTED.0 => {}
                Err(e) => {
                    log("error", &format!("ConnectNamedPipe: {e}"));
                    thread::sleep(Duration::from_millis(500));
                    // SAFETY: valid handle.
                    unsafe {
                        let _ = DisconnectNamedPipe(pipe);
                    }
                    continue;
                }
            }
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            log("info", "GUI client connected");
            handle_client(pipe, &daemon);
            // SAFETY: valid handle; the client end is closed / done.
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
            }
            log("info", "GUI client disconnected (daemon worker stays autonomous)");
        }
        // SAFETY: we own the handle.
        unsafe {
            let _ = CloseHandle(pipe);
        }
    }

    /// Attaches one GUI client session to the autonomous daemon worker.
    /// Closing the GUI pipe detaches cleanly WITHOUT killing the running worker;
    /// only an explicit `stop_sharing` op or `{"cmd":"stop"}` command stops the worker.
    fn handle_client(pipe: HANDLE, daemon: &Arc<std::sync::Mutex<DaemonState>>) {
        let (otx, orx) = channel::<Vec<u8>>(); // service -> client
        let (itx, irx) = channel::<Vec<u8>>(); // client -> service
        let stop_pump = Arc::new(AtomicBool::new(false));
        let pump_thread = {
            let (mut p, sp) = (WinPipe(pipe), stop_pump.clone());
            thread::spawn(move || {
                let r = pump(&mut p, &orx, &itx, &sp);
                if let Err(e) = r {
                    log("info", &format!("pipe closed: {e}"));
                }
            })
        };
        let fail = |otx: &std::sync::mpsc::Sender<Vec<u8>>, m: &str| {
            log("warn", m);
            let mut l = status_json(State::Error, "none", None, "", &format!("service: {m}")).to_string();
            l.push('\n');
            let _ = otx.send(l.into_bytes());
        };

        let first = read_first_line(&irx, SPAWN_TIMEOUT).and_then(|(line, rest)| parse_client_op(&line).map(|op| (op, rest)));
        let (op, rest) = match first {
            Ok(v) => v,
            Err(m) => {
                fail(&otx, &m);
                drop(otx);
                let _ = pump_thread.join();
                thread::sleep(Duration::from_millis(150));
                return;
            }
        };

        let my_id: u64;
        match op {
            ClientOp::StopSharing => {
                log("info", "GUI requested stop_sharing");
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.desired_enabled = false;
                g.restart_requested = true;
                g.client_tx = None;
                let args = g.desired_args.clone();
                drop(g);
                save_boot_config(false, &args);
                drop(otx);
                let _ = pump_thread.join();
                return;
            }
            ClientOp::Attach(args) | ClientOp::Spawn(args) => {
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                g.client_id = g.client_id.wrapping_add(1);
                my_id = g.client_id;
                let already_matching = g.worker_running && g.desired_enabled && g.active_args == args;
                // Only live-changeable settings differ (fps / idle fps / quality / resolution / audio):
                // push them to the running worker with set_* commands instead of restarting it, so
                // the stream is never interrupted and the worker ends up with the GUI's settings.
                let live_cmds = if g.worker_running && g.desired_enabled && !already_matching && g.worker_stdin.is_some() {
                    rv_host_win::service_proto::live_update_commands(&g.active_args, &args)
                } else {
                    None
                };
                if let Some(cmds) = live_cmds {
                    log(
                        "info",
                        &format!(
                            "GUI attached seamlessly; applying its settings live ({}) source=gui-attach",
                            rv_host_win::service_proto::LiveSettings::from_args(&args).describe()
                        ),
                    );
                    if let Some(stdin) = g.worker_stdin.as_mut() {
                        for c in &cmds {
                            let _ = stdin.write_all(c.as_bytes());
                        }
                        let _ = stdin.flush();
                    }
                    g.active_args = args.clone();
                    g.desired_args = args.clone();
                    g.args_source = "gui-attach";
                    for line in g.cache.snapshot() {
                        let _ = otx.send(line);
                    }
                    g.client_tx = Some(otx.clone());
                    drop(g);
                    save_boot_config(true, &args);
                } else if already_matching {
                    log("info", "GUI attached seamlessly to running daemon worker (zero disconnect)");
                    for line in g.cache.snapshot() {
                        let _ = otx.send(line);
                    }
                    g.client_tx = Some(otx.clone());
                } else {
                    log("info", &format!("GUI configuring daemon worker: {}", args.join(" ")));
                    g.desired_enabled = true;
                    g.desired_args = args.clone();
                    g.args_source = "gui-attach";
                    if g.worker_running {
                        g.restart_requested = true;
                    }
                    g.client_tx = Some(otx.clone());
                    drop(g);
                    save_boot_config(true, &args);
                }
            }
        }

        // Relay GUI commands -> current worker stdin.
        let mut pending_bytes = rest;
        let mut explicit_stop = false;
        while !STOP.load(Ordering::SeqCst) {
            // Maintenance ops (`{"op":...}`) are for the service itself, never for the worker.
            for op in extract_service_ops(&mut pending_bytes) {
                handle_service_op(daemon.clone(), op);
            }
            if !pending_bytes.is_empty() {
                if let Ok(s) = std::str::from_utf8(&pending_bytes) {
                    if s.lines().any(|l| {
                        serde_json::from_str::<serde_json::Value>(l.trim())
                            .ok()
                            .and_then(|v| v.get("cmd").and_then(|c| c.as_str()).map(|c| c == "stop"))
                            == Some(true)
                    }) {
                        explicit_stop = true;
                    }
                }
                let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                if explicit_stop {
                    log("info", "GUI sent explicit stop command -> stopping daemon worker");
                    g.desired_enabled = false;
                    g.restart_requested = true;
                    let args = g.desired_args.clone();
                    if let Some(stdin) = g.worker_stdin.as_mut() {
                        let _ = stdin.write_all(&pending_bytes).and_then(|_| stdin.flush());
                    }
                    drop(g);
                    // "Dừng" only stops THIS session's sharing. The boot daemon stays enabled, so the
                    // next power-on / service restart again shows the lock screen on a plugged tablet
                    // (before, one press of "Dừng" persisted enabled=false and killed boot-time use).
                    save_boot_config(true, &args);
                    pending_bytes.clear();
                    break;
                }
                if let Some(stdin) = g.worker_stdin.as_mut() {
                    let _ = stdin.write_all(&pending_bytes).and_then(|_| stdin.flush());
                    // Live settings changed in the GUI (set_quality / set_fps / ...) also update the
                    // persisted boot config, so the next boot's worker has the same settings.
                    let mut persisted = g.desired_args.clone();
                    let mut changed = false;
                    if let Ok(text) = std::str::from_utf8(&pending_bytes) {
                        for l in text.lines() {
                            changed |= rv_host_win::service_proto::apply_live_command(&mut persisted, l);
                        }
                    }
                    if changed {
                        g.desired_args = persisted.clone();
                        g.active_args = persisted.clone();
                        g.args_source = "gui-live-command";
                        drop(g);
                        persist_live_args(&persisted);
                    } else {
                        drop(g);
                    }
                    pending_bytes.clear();
                } else {
                    // Worker is still starting up: keep buffered up to 16 KiB and retry on next tick.
                    if pending_bytes.len() > 16 * 1024 {
                        pending_bytes.clear();
                    }
                }
            }

            match irx.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => pending_bytes.extend_from_slice(&chunk),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let g = daemon.lock().unwrap_or_else(|e| e.into_inner());
                    if g.client_id != my_id || g.client_tx.is_none() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        // Wait briefly for explicit stop to complete so the GUI knows USB handles are released.
        if explicit_stop {
            let t0 = Instant::now();
            while t0.elapsed() < STOP_GRACE + Duration::from_millis(500) {
                let running = daemon.lock().unwrap_or_else(|e| e.into_inner()).worker_running;
                if !running {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        {
            let mut g = daemon.lock().unwrap_or_else(|e| e.into_inner());
            if g.client_id == my_id {
                g.client_tx = None;
            }
        }
        drop(otx);
        stop_pump.store(true, Ordering::SeqCst);
        let _ = pump_thread.join();
    }

    struct Worker {
        process: HANDLE,
        pid: u32,
        stdin: Option<std::fs::File>,
        stdout: Option<std::fs::File>,
        /// Kill-on-close Job Object owned by `RemoteViewSvc` so any service exit/crash/update
        /// immediately terminates `--host-worker` (and any child `--input-helper`), preventing
        /// orphaned workers from holding port 47800 (`os error 10048`) or USB handles.
        _job: Option<crate::job::ChildJob>,
    }

    impl Worker {
        fn running(&self) -> bool {
            // SAFETY: valid process handle.
            unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
        }
        fn wait(&self, d: Duration) -> bool {
            // SAFETY: valid process handle.
            unsafe { WaitForSingleObject(self.process, d.as_millis() as u32) == WAIT_OBJECT_0 }
        }
        fn kill(&self) {
            // SAFETY: valid process handle.
            unsafe {
                let _ = TerminateProcess(self.process, 1);
                WaitForSingleObject(self.process, 2000);
            }
        }
        fn exit_code(&self) -> Option<u32> {
            let mut c = 0u32;
            // SAFETY: valid process handle.
            unsafe { GetExitCodeProcess(self.process, &mut c) }.ok().map(|_| c)
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            // SAFETY: we own the process handle.
            unsafe {
                let _ = CloseHandle(self.process);
            }
        }
    }

    /// Enables a named privilege (e.g. `"SeTcbPrivilege"`) on `token` using
    /// `LookupPrivilegeValueW` + `AdjustTokenPrivileges` and checks `ERROR_NOT_ALL_ASSIGNED`.
    fn enable_privilege(token: HANDLE, priv_name: &str) -> Result<(), String> {
        let wname = wide(priv_name);
        let mut luid = LUID::default();
        // SAFETY: valid NUL-terminated privilege name and LUID out pointer.
        unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(wname.as_ptr()), &mut luid) }
            .map_err(|e| format!("LookupPrivilegeValueW({priv_name}): {e}"))?;
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // SAFETY: valid token handle and initialized TOKEN_PRIVILEGES.
        unsafe { AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None) }
            .map_err(|e| format!("AdjustTokenPrivileges({priv_name}): {e}"))?;
        // SAFETY: AdjustTokenPrivileges returns Ok even when the privilege is not held;
        // GetLastError() == ERROR_NOT_ALL_ASSIGNED detects that case.
        if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            return Err(format!("AdjustTokenPrivileges({priv_name}): ERROR_NOT_ALL_ASSIGNED"));
        }
        Ok(())
    }

    /// Launches `<this exe> --host-worker <args>` as SYSTEM in the given console `session`.
    fn spawn_worker(args: &[String], session: u32) -> Result<Worker, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = quote_arg(&exe.to_string_lossy());
        cmd.push_str(" --host-worker");
        for a in args {
            cmd.push(' ');
            cmd.push_str(&quote_arg(a));
        }
        let mut cmdw = wide(&cmd);
        let mut desktop = wide("winsta0\\default");
        // SAFETY: plain Win32 calls; every handle opened here is closed on all paths below.
        unsafe {
            if session == 0xFFFF_FFFF {
                return Err("không có phiên console đang hoạt động".into());
            }
            let mut me = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_QUERY
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID
                    | TOKEN_ADJUST_PRIVILEGES,
                &mut me,
            )
            .map_err(|e| format!("OpenProcessToken: {e}"))?;
            // Enable SeTcbPrivilege BEFORE calling SetTokenInformation(TokenUIAccess = 1)
            // (Windows requires SE_TCB_NAME on the calling token to grant UIAccess).
            match enable_privilege(me, "SeTcbPrivilege") {
                Ok(()) => log("info", "worker token: SeTcbPrivilege enabled on service token"),
                Err(e) => log("warn", &format!("worker token: failed to enable SeTcbPrivilege: {e}")),
            }
            if let Err(e) = enable_privilege(me, "SeAssignPrimaryTokenPrivilege") {
                log("warn", &format!("worker token: failed to enable SeAssignPrimaryTokenPrivilege: {e}"));
            }
            if let Err(e) = enable_privilege(me, "SeIncreaseQuotaPrivilege") {
                log("warn", &format!("worker token: failed to enable SeIncreaseQuotaPrivilege: {e}"));
            }
            let mut primary = HANDLE::default();
            let r = DuplicateTokenEx(me, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut primary);
            let _ = CloseHandle(me);
            r.map_err(|e| format!("DuplicateTokenEx: {e}"))?;
            if let Err(e) = SetTokenInformation(primary, TokenSessionId, &session as *const u32 as *const c_void, 4) {
                let _ = CloseHandle(primary);
                return Err(format!("SetTokenInformation(SessionId {session}): {e}"));
            }
            // Also enable SeTcbPrivilege on the worker token so it can spawn the user-token
            // UIAccess input helper if Windows 11 denies LocalSystem injection on Default desktop.
            if let Err(e) = enable_privilege(primary, "SeTcbPrivilege") {
                log("warn", &format!("worker token: failed to enable SeTcbPrivilege on primary token: {e}"));
            }
            // Grant UIAccess so SYSTEM worker in the user session can call
            // InjectSyntheticPointerInput and SendInput without ERROR_ACCESS_DENIED (0x80070005).
            let ui_access: u32 = 1;
            match SetTokenInformation(primary, TokenUIAccess, &ui_access as *const u32 as *const c_void, 4) {
                Ok(()) => log("info", &format!("worker token: TokenUIAccess=1 granted (session {session})")),
                Err(e) => log("warn", &format!("worker token: SetTokenInformation(TokenUIAccess=1) failed (session {session}): {e}")),
            }

            // Environment of the logged-on user (APPDATA / LOCALAPPDATA: same USB token + logs as
            // the user's own worker). Not available on the sign-in screen: fall back to SYSTEM's.
            let mut env: *mut c_void = std::ptr::null_mut();
            let mut user_tok = HANDLE::default();
            if WTSQueryUserToken(session, &mut user_tok).is_ok() {
                if CreateEnvironmentBlock(&mut env, Some(user_tok), false).is_err() {
                    env = std::ptr::null_mut();
                }
                let _ = CloseHandle(user_tok);
            }

            let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: std::ptr::null_mut(), bInheritHandle: true.into() };
            let (mut in_r, mut in_w, mut out_r, mut out_w) = (HANDLE::default(), HANDLE::default(), HANDLE::default(), HANDLE::default());
            let close_all = |hs: &[HANDLE]| {
                for h in hs {
                    if !h.is_invalid() {
                        let _ = CloseHandle(*h);
                    }
                }
            };
            let pipes = CreatePipe(&mut in_r, &mut in_w, Some(&sa), 0)
                .and_then(|_| CreatePipe(&mut out_r, &mut out_w, Some(&sa), 0))
                // the parent's ends must not leak into the child
                .and_then(|_| SetHandleInformation(in_w, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)))
                .and_then(|_| SetHandleInformation(out_r, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)));
            if let Err(e) = pipes {
                close_all(&[in_r, in_w, out_r, out_w, primary]);
                if !env.is_null() {
                    let _ = DestroyEnvironmentBlock(env);
                }
                return Err(format!("CreatePipe: {e}"));
            }

            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: in_r,
                hStdOutput: out_w,
                hStdError: out_w, // panics / stray text end up as (non-JSON) log lines in the GUI
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let job = crate::job::ChildJob::new();
            if job.is_none() {
                log("warn", "worker job: failed to create kill-on-close Job Object");
            }
            // Start suspended so the worker is assigned to the kill-on-close Job Object before
            // executing a single instruction (zero race window for orphaned workers).
            let flags = CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | if env.is_null() { PROCESS_CREATION_FLAGS(0) } else { CREATE_UNICODE_ENVIRONMENT };
            let r = CreateProcessAsUserW(
                Some(primary),
                PCWSTR::null(),
                Some(PWSTR(cmdw.as_mut_ptr())),
                None,
                None,
                true,
                flags,
                if env.is_null() { None } else { Some(env as *const c_void) },
                PCWSTR::null(),
                &si,
                &mut pi,
            );
            close_all(&[in_r, out_w, primary]);
            if !env.is_null() {
                let _ = DestroyEnvironmentBlock(env);
            }
            if let Err(e) = r {
                close_all(&[in_w, out_r]);
                return Err(format!("CreateProcessAsUser: {e}"));
            }
            if let Some(ref j) = job {
                match j.assign_handle(pi.hProcess) {
                    Ok(()) => log("info", &format!("worker pid {} assigned to kill-on-close Job Object", pi.dwProcessId)),
                    Err(e) => log("warn", &format!("worker pid {}: {e}", pi.dwProcessId)),
                }
            }
            let resumed = ResumeThread(pi.hThread);
            let _ = CloseHandle(pi.hThread);
            if resumed == u32::MAX {
                let _ = TerminateProcess(pi.hProcess, 1);
                let _ = CloseHandle(pi.hProcess);
                close_all(&[in_w, out_r]);
                return Err("ResumeThread failed for worker".into());
            }
            Ok(Worker {
                process: pi.hProcess,
                pid: pi.dwProcessId,
                stdin: Some(std::fs::File::from_raw_handle(in_w.0)),
                stdout: Some(std::fs::File::from_raw_handle(out_r.0)),
                _job: job,
            })
        }
    }

    // ----------------------------------------------------------------------
    // install / uninstall (elevated)
    // ----------------------------------------------------------------------

    struct Sc(SC_HANDLE);
    impl Drop for Sc {
        fn drop(&mut self) {
            // SAFETY: we own the handle.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }

    fn open_scm(access: u32) -> Result<Sc, String> {
        // SAFETY: null machine / database = local active database.
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Sc).map_err(|e| format!("OpenSCManager: {e}"))
    }

    fn open_service(scm: &Sc, access: u32) -> windows::core::Result<Sc> {
        let name = wide(SERVICE_NAME);
        // SAFETY: NUL-terminated name.
        unsafe { OpenServiceW(scm.0, PCWSTR(name.as_ptr()), access) }.map(Sc)
    }

    /// Whether the service is registered (works without elevation).
    #[allow(dead_code)]
    pub fn service_installed() -> bool {
        open_scm(SC_MANAGER_CONNECT).ok().is_some_and(|scm| open_service(&scm, SERVICE_QUERY_STATUS).is_ok())
    }

    /// Queries `RemoteViewSvc`'s configured binary path (read-only `SERVICE_QUERY_CONFIG`,
    /// works without admin elevation). Returns `None` if the service is not installed or
    /// cannot be queried; `Some(true)` if it matches the running exe; `Some(false)` otherwise.
    #[allow(dead_code)]
    pub fn service_bin_matches_current_exe() -> Option<bool> {
        // The service now lives in Program Files (not next to the GUI exe).
        let exe = super::service_exe_path();
        let scm = open_scm(SC_MANAGER_CONNECT).ok()?;
        let svc = open_service(&scm, SERVICE_QUERY_CONFIG).ok()?;
        let mut needed = 0u32;
        // First call asks for required buffer size (fails with ERROR_INSUFFICIENT_BUFFER).
        // SAFETY: valid handle; null buffer with size 0 queries the byte count.
        let _ = unsafe { QueryServiceConfigW(svc.0, None, 0, &mut needed) };
        if needed == 0 {
            return None;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let buf_bytes = (words * std::mem::size_of::<usize>()) as u32;
        let cfg_ptr = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
        // SAFETY: `buf` is usize-aligned, at least `needed` bytes, and outlives the call.
        unsafe { QueryServiceConfigW(svc.0, Some(cfg_ptr), buf_bytes, &mut needed) }.ok()?;
        // SAFETY: `QueryServiceConfigW` succeeded and populated `lpBinaryPathName` inside `buf`.
        let bin_pwstr = unsafe { (*cfg_ptr).lpBinaryPathName };
        if bin_pwstr.is_null() {
            return Some(false);
        }
        // SAFETY: `lpBinaryPathName` is a NUL-terminated UTF-16 string within `buf`.
        let configured = unsafe { bin_pwstr.to_string().ok()? };
        Some(super::bin_path_matches(&configured, &exe))
    }

    /// `true` when `RemoteViewSvc` is installed AND points to a different exe path than current_exe.
    #[allow(dead_code)]
    pub fn service_needs_repoint() -> bool {
        service_bin_matches_current_exe() == Some(false)
    }

    fn mono_ms() -> u64 {
        static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        T0.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    fn run_hidden(exe: &str, args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new(exe)
            .args(args)
            .creation_flags(NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    }

    fn ensure_gui_dir_acl() {
        let Some(dir) = super::gui_state_dir() else { return };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log("warn", &format!("gui-state: cannot create {}: {e}", dir.display()));
            return;
        }
        // Grant Authenticated Users (*S-1-5-11) Modify permission on %ProgramData%\RemoteView\gui
        // so non-admin GUI sessions can always clear/set gui_user_quit and gui_exe_path.txt.
        let dir_s = dir.to_string_lossy();
        match run_hidden("icacls", &[&dir_s, "/grant", "*S-1-5-11:(OI)(CI)M", "/Q"]) {
            Ok(st) if st.success() => {}
            Ok(st) => log("warn", &format!("gui-state: icacls returned {st} on {dir_s}")),
            Err(e) => log("warn", &format!("gui-state: icacls failed on {dir_s}: {e}")),
        }
    }

    /// Decodes a `FirewallRules` registry value: REG_SZ is UTF-16LE (reading it as UTF-8 never matched,
    /// so the rules used to be deleted and re-added every minute). A UTF-8 fallback keeps odd values working.
    fn decode_reg_sz(bytes: &[u8]) -> String {
        if bytes.len() >= 2 && bytes.len() % 2 == 0 && (bytes[1] == 0 || bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count() * 2 > bytes.len() / 2) {
            let u: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&u).trim_end_matches('\0').to_string()
        } else {
            String::from_utf8_lossy(bytes).trim_end_matches('\0').to_string()
        }
    }

    /// `v2.31|Action=Allow|Active=TRUE|Dir=In|...|Name=<name>|...`: exact `|`-delimited field match.
    fn rule_value_matches(value: &str, name: &str) -> bool {
        let want_name = format!("Name={name}");
        let (mut n, mut active, mut allow) = (false, false, false);
        for f in value.split('|') {
            if f == want_name {
                n = true;
            } else if f == "Active=TRUE" {
                active = true;
            } else if f == "Action=Allow" {
                allow = true;
            }
        }
        n && active && allow
    }

    /// Checks Windows Defender Firewall rule registry storage directly (<0.5 ms, locale-independent)
    /// verifying the rule is both `Active=TRUE` and `Action=Allow`; when the registry has no matching
    /// entry it asks `netsh` before declaring the rule missing.
    fn firewall_rule_active(name: &str) -> bool {
        use winreg::{enums::*, RegKey};
        const FW_RULES: &str =
            r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules";
        if let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(FW_RULES, KEY_READ) {
            for item in key.enum_values().flatten() {
                if rule_value_matches(&decode_reg_sz(&item.1.bytes), name) {
                    return true;
                }
            }
        }
        // Not in the registry (or no access): `show rule` exits 0 only when a rule matches. It does
        // not check Active/Allow, but a rule that exists is far more likely fine than worth deleting.
        let arg = format!("name={name}");
        run_hidden("netsh", &["advfirewall", "firewall", "show", "rule", &arg])
            .is_ok_and(|st| st.success())
    }

    #[cfg(test)]
    mod fw_tests {
        use super::{decode_reg_sz, rule_value_matches};

        #[test]
        fn utf16_registry_value_matches() {
            let s = "v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=47800|Profile=Public|Name=RemoteView UDP 47800 In|Desc=x|";
            let mut b: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            b.extend_from_slice(&[0, 0]);
            let d = decode_reg_sz(&b);
            assert!(rule_value_matches(&d, "RemoteView UDP 47800 In"));
            assert!(!rule_value_matches(&d, "RemoteView UDP 47800 Out"));
            assert!(!rule_value_matches(&d.replace("Active=TRUE", "Active=FALSE"), "RemoteView UDP 47800 In"));
            assert!(!rule_value_matches(&d.replace("Action=Allow", "Action=Block"), "RemoteView UDP 47800 In"));
            // prefix of another rule name must not match
            assert!(!rule_value_matches(&d, "RemoteView UDP 47800"));
        }

        #[test]
        fn utf8_fallback_still_works() {
            let d = decode_reg_sz(b"v2.31|Action=Allow|Active=TRUE|Name=A|");
            assert!(rule_value_matches(&d, "A"));
        }
    }

    /// True when both inbound and outbound UDP 47800 firewall rules are present and active.
    pub fn firewall_rules_present() -> bool {
        firewall_rule_active("RemoteView UDP 47800 In")
            && firewall_rule_active("RemoteView UDP 47800 Out")
    }

    /// Idempotently creates Windows Defender Firewall rules allowing UDP port 47800 (inbound &
    /// outbound) and `RemoteViewSvc.exe` across Domain, Private, and Public profiles so LAN/hotspot
    /// connections succeed without manual firewall configuration.
    fn ensure_firewall_rules() {
        let port_rules: [(&str, &str); 2] = [
            ("RemoteView UDP 47800 In", "in"),
            ("RemoteView UDP 47800 Out", "out"),
        ];
        for (name, dir) in port_rules {
            if firewall_rule_active(name) {
                log("info", &format!("firewall: rule '{name}' active"));
                continue;
            }
            let name_arg = format!("name={name}");
            let dir_arg = format!("dir={dir}");
            // Remove any stale/disabled rule with the same name before re-adding cleanly.
            let _ = run_hidden("netsh", &["advfirewall", "firewall", "delete", "rule", &name_arg]);
            match run_hidden(
                "netsh",
                &[
                    "advfirewall",
                    "firewall",
                    "add",
                    "rule",
                    &name_arg,
                    &dir_arg,
                    "action=allow",
                    "protocol=UDP",
                    "localport=47800",
                    "profile=any",
                    "enable=yes",
                ],
            ) {
                Ok(st) if st.success() => log("info", &format!("firewall: added rule '{name}' (UDP 47800, profile=any)")),
                Ok(st) => log("warn", &format!("firewall: failed to add rule '{name}' (exit={st})")),
                Err(e) => log("warn", &format!("firewall: netsh error for '{name}': {e}")),
            }
        }
        let svc_exe = super::service_exe_path();
        let prog_rule = "RemoteView Service UDP";
        if svc_exe.exists() && !firewall_rule_active(prog_rule) {
            let name_arg = format!("name={prog_rule}");
            let prog_arg = format!("program={}", svc_exe.to_string_lossy());
            let _ = run_hidden("netsh", &["advfirewall", "firewall", "delete", "rule", &name_arg]);
            match run_hidden(
                "netsh",
                &[
                    "advfirewall",
                    "firewall",
                    "add",
                    "rule",
                    &name_arg,
                    "dir=in",
                    "action=allow",
                    "protocol=UDP",
                    &prog_arg,
                    "profile=any",
                    "enable=yes",
                ],
            ) {
                Ok(st) if st.success() => log("info", &format!("firewall: added program rule '{prog_rule}'")),
                Ok(st) => log("warn", &format!("firewall: failed to add program rule '{prog_rule}' (exit={st})")),
                Err(e) => log("warn", &format!("firewall: netsh error for '{prog_rule}': {e}")),
            }
        }
    }

    fn sas_policy_enabled() -> bool {
        use winreg::{enums::*, RegKey};
        const SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(SUBKEY, KEY_READ)
            .ok()
            .and_then(|k| k.get_value::<u32, _>("SoftwareSASGeneration").ok())
            .is_some_and(|v| v & 1 != 0)
    }

    /// Read-only system preflight check (safe to run from both non-elevated GUI and SYSTEM service).
    pub fn preflight_check() -> super::PreflightStatus {
        let (service_installed, service_running) = match open_scm(SC_MANAGER_CONNECT)
            .ok()
            .and_then(|scm| open_service(&scm, SERVICE_QUERY_STATUS).ok())
        {
            Some(svc) => (true, state_of(&svc) == Some(SERVICE_RUNNING)),
            None => (false, false),
        };
        let service_in_program_files = service_bin_matches_current_exe() == Some(true);
        let firewall_ok = firewall_rules_present();
        let vdd_ok = crate::driver::vdd_health_check().is_ok();
        let sas_policy_ok = sas_policy_enabled();
        super::PreflightStatus {
            service_installed,
            service_running,
            service_in_program_files,
            firewall_ok,
            vdd_ok,
            sas_policy_ok,
        }
    }

    /// Finds PIDs of `RemoteView.exe` running inside `target_session`.
    fn find_gui_pids_in_session(target_session: u32) -> Vec<u32> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        let mut pids = Vec::new();
        // SAFETY: ToolHelp32 snapshot & iteration; handle closed before returning.
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return pids;
            };
            let mut pe = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&pe.szExeFile[..end]);
                    // RemoteViewSvc.exe in a user session is the same GUI binary (the service itself
                    // only ever runs in session 0).
                    if exe_name.eq_ignore_ascii_case("RemoteView.exe") || exe_name.eq_ignore_ascii_case("RemoteViewSvc.exe") {
                        let mut sess = 0u32;
                        if ProcessIdToSessionId(pe.th32ProcessID, &mut sess).is_ok()
                            && sess == target_session
                        {
                            pids.push(pe.th32ProcessID);
                        }
                    }
                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
        pids
    }

    fn spawn_gui_minimized(session: u32, gui_exe: &std::path::Path) -> Result<u32, String> {
        let mut cmdw = wide(&format!("{} --minimized", quote_arg(&gui_exe.to_string_lossy())));
        let mut desktop = wide(r"winsta0\default");
        // SAFETY: Win32 token/env/process handles are closed on every exit path.
        unsafe {
            let mut user_tok = HANDLE::default();
            WTSQueryUserToken(session, &mut user_tok)
                .map_err(|e| format!("WTSQueryUserToken(session {session}): {e}"))?;
            let mut primary = HANDLE::default();
            let dup = DuplicateTokenEx(
                user_tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary,
            );
            let _ = CloseHandle(user_tok);
            dup.map_err(|e| format!("DuplicateTokenEx(gui): {e}"))?;

            let mut env: *mut c_void = std::ptr::null_mut();
            if CreateEnvironmentBlock(&mut env, Some(primary), false).is_err() {
                env = std::ptr::null_mut();
            }
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let flags = if env.is_null() {
                PROCESS_CREATION_FLAGS(0)
            } else {
                CREATE_UNICODE_ENVIRONMENT
            };
            let created = CreateProcessAsUserW(
                Some(primary),
                PCWSTR::null(),
                Some(PWSTR(cmdw.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                if env.is_null() { None } else { Some(env as *const c_void) },
                PCWSTR::null(),
                &si,
                &mut pi,
            );
            let _ = CloseHandle(primary);
            if !env.is_null() {
                let _ = DestroyEnvironmentBlock(env);
            }
            created.map_err(|e| format!("CreateProcessAsUserW(gui): {e}"))?;
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
            Ok(pi.dwProcessId)
        }
    }

    /// Watchdog for the main GUI (`RemoteView.exe`) inside the active logged-on console session:
    /// relaunches minimized to tray if crashed, killed, or terminated by its in-session UI hang
    /// watchdog (unless the user explicitly clicked Quit or a GUI self-update is in progress).
    /// Also periodically re-verifies UDP 47800 firewall rules (Registry check <0.5 ms).
    fn gui_watchdog_loop(daemon: Arc<std::sync::Mutex<DaemonState>>) {
        let mut last_relaunch: Option<Instant> = None;
        let mut last_fw_check = Instant::now();
        while !STOP.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_secs(4));
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            if last_fw_check.elapsed() >= Duration::from_secs(60) {
                last_fw_check = Instant::now();
                if !firewall_rules_present() {
                    ensure_firewall_rules();
                }
            }
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            if session == 0 || session == 0xFFFF_FFFF {
                continue;
            }
            // Verify an interactive user is actually logged in (fails on Winlogon lock screen).
            let has_console_user = unsafe {
                let mut tok = HANDLE::default();
                if WTSQueryUserToken(session, &mut tok).is_ok() {
                    let _ = CloseHandle(tok);
                    true
                } else {
                    false
                }
            };
            if !has_console_user {
                continue;
            }
            let install_hold = daemon.lock().unwrap_or_else(|e| e.into_inner()).install_hold;
            let update_busy = UPDATE_JOB.load(Ordering::SeqCst) || super::gui_update_in_progress();
            let user_quit = super::gui_user_quit_path().is_some_and(|p| p.exists());
            let gui_running = !find_gui_pids_in_session(session).is_empty();

            if !super::should_relaunch_gui(has_console_user, update_busy, install_hold, user_quit, gui_running) {
                continue;
            }
            if last_relaunch.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                continue;
            }
            // The GUI records its own path on every start. Before it ever ran (fresh install, record
            // lost) fall back to the service binary itself: it is the same exe and starts the GUI
            // when launched without `--service`, so the tray icon is there after the first logon.
            let recorded = super::gui_exe_record_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|s| std::path::PathBuf::from(s.trim()))
                .filter(|p| {
                    p.exists()
                        && !p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.to_ascii_lowercase().contains(".old"))
                });
            let Some(gui_exe) = recorded.or_else(|| Some(super::service_exe_path()).filter(|p| p.exists())) else {
                continue;
            };
            last_relaunch = Some(Instant::now());
            match spawn_gui_minimized(session, &gui_exe) {
                Ok(pid) => log(
                    "info",
                    &format!("gui-watchdog: relaunched {} --minimized (pid {pid}, session {session})", gui_exe.display()),
                ),
                Err(e) => log("warn", &format!("gui-watchdog: relaunch failed: {e}")),
            }
        }
    }

    /// Enables Windows Software SAS policy (`SoftwareSASGeneration = 1`) so `SendSAS(FALSE)`
    /// works for Ctrl+Alt+Del from the LocalSystem service. Non-fatal if policy is locked.
    fn enable_software_sas() {
        use winreg::{enums::*, RegKey};
        const SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
        const VALUE: &str = "SoftwareSASGeneration";
        let key = match RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey(SUBKEY) {
            Ok((k, _)) => k,
            Err(e) => {
                log("warn", &format!("sas policy: cannot open {SUBKEY}: {e}"));
                return;
            }
        };
        let cur: u32 = key.get_value(VALUE).unwrap_or(0);
        if cur & 1 != 0 {
            log("info", &format!("sas policy: {VALUE} already {cur}"));
            return;
        }
        let target = cur | 1;
        match key.set_value(VALUE, &target) {
            Ok(()) => log("info", &format!("sas policy: set {VALUE} = {target}")),
            Err(e) => log("warn", &format!("sas policy: failed to set {VALUE}: {e}")),
        }
    }

    fn state_of(svc: &Sc) -> Option<SERVICE_STATUS_CURRENT_STATE> {
        let mut st = SERVICE_STATUS::default();
        // SAFETY: valid handle + out struct.
        unsafe { QueryServiceStatus(svc.0, &mut st) }.ok().map(|_| st.dwCurrentState)
    }

    fn stop_and_wait(svc: &Sc) {
        let mut st = SERVICE_STATUS::default();
        // SAFETY: valid handle + out struct.
        let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) };
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(15) && state_of(svc).is_some_and(|s| s != SERVICE_STOPPED) {
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Creates or updates the service (auto start, LocalSystem, `"<this exe>" --service`) and starts it.
    /// Copies the running (elevated) exe to `%ProgramFiles%\RemoteView\RemoteViewSvc.exe` so the
    /// SYSTEM service never runs a binary a standard user can overwrite.
    fn place_service_exe() -> Result<std::path::PathBuf, String> {
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let dest = super::service_exe_path();
        if me.to_string_lossy().eq_ignore_ascii_case(&dest.to_string_lossy()) {
            return Ok(dest);
        }
        let dir = dest.parent().ok_or("đường dẫn dịch vụ không hợp lệ")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("không tạo được {}: {e}", dir.display()))?;
        let new = dest.with_file_name("RemoteViewSvc.new.exe");
        let _ = std::fs::remove_file(&new);
        std::fs::copy(&me, &new).map_err(|e| format!("không chép được dịch vụ vào {}: {e}", dir.display()))?;
        if dest.exists() {
            crate::update::swap_files(&dest, &new)?;
        } else {
            std::fs::rename(&new, &dest).map_err(|e| format!("không đặt được {}: {e}", dest.display()))?;
        }
        log("info", &format!("install: dịch vụ đặt tại {}", dest.display()));
        Ok(dest)
    }

    fn install_service() -> Result<(), String> {
        // Stop first: the old service image may still be running from the destination path.
        if let Ok(scm) = open_scm(SC_MANAGER_ALL_ACCESS) {
            if let Ok(svc) = open_service(&scm, SERVICE_ALL_ACCESS) {
                if state_of(&svc).is_some_and(|s| s != SERVICE_STOPPED) {
                    stop_and_wait(&svc);
                }
            }
        }
        let exe = place_service_exe()?;
        let bin = wide(&super::expected_bin_path(&exe));
        let (name, display) = (wide(SERVICE_NAME), wide(SERVICE_DISPLAY));
        let scm = open_scm(SC_MANAGER_ALL_ACCESS)?;
        let svc = match open_service(&scm, SERVICE_ALL_ACCESS) {
            Ok(svc) => {
                // Already there (maybe an older exe path): stop, repoint, start again.
                if state_of(&svc).is_some_and(|s| s != SERVICE_STOPPED) {
                    stop_and_wait(&svc);
                }
                // SAFETY: valid handle; wide strings outlive the call; NULL = leave unchanged.
                unsafe {
                    ChangeServiceConfigW(
                        svc.0,
                        ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        PCWSTR(bin.as_ptr()),
                        PCWSTR::null(),
                        None,
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR(display.as_ptr()),
                    )
                }
                .map_err(|e| format!("ChangeServiceConfig: {e}"))?;
                log("info", "install: service updated");
                svc
            }
            Err(e) if code(&e) == ERROR_SERVICE_DOES_NOT_EXIST.0 => {
                // SAFETY: as above; NULL start name = LocalSystem.
                let svc = unsafe {
                    CreateServiceW(
                        scm.0,
                        PCWSTR(name.as_ptr()),
                        PCWSTR(display.as_ptr()),
                        SERVICE_ALL_ACCESS,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        PCWSTR(bin.as_ptr()),
                        PCWSTR::null(),
                        None,
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR::null(),
                    )
                }
                .map(Sc)
                .map_err(|e| format!("CreateService: {e}"))?;
                log("info", "install: service created");
                svc
            }
            Err(e) => return Err(format!("OpenService: {e}")),
        };
        let mut desc = wide("Tự động chạy RemoteView ngay khi bật máy (cắm cáp USB là nhận cả màn hình khóa / đăng nhập / UAC).");
        let info = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(desc.as_mut_ptr()) };
        // SAFETY: `info` outlives the call. Cosmetic: errors ignored.
        let _ = unsafe { ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, Some(&info as *const _ as *const c_void)) };
        // Configure automatic SCM recovery (restart after 2s, 5s, 10s; reset failure count after 24h).
        let mut actions = [
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 2_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 10_000 },
        ];
        let fa = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86_400,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        // SAFETY: `actions` and `fa` live for the duration of the call.
        let _ = unsafe { ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some(&fa as *const _ as *const c_void)) };
        let flag = SERVICE_FAILURE_ACTIONS_FLAG {
            fFailureActionsOnNonCrashFailures: windows::Win32::Foundation::TRUE,
        };
        // SAFETY: `flag` lives for the duration of the call.
        let _ = unsafe { ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, Some(&flag as *const _ as *const c_void)) };
        // Ensure a valid machine-wide boot config exists so the daemon starts immediately on boot.
        if let Some(p) = service_config_path() {
            if !p.exists() {
                let _ = ServiceBootConfig::default().save_to(&p);
            }
        }
        ensure_gui_dir_acl();
        enable_software_sas();
        ensure_firewall_rules();
        // SAFETY: valid handle, no start arguments.
        match unsafe { StartServiceW(svc.0, None) } {
            Ok(()) => {}
            Err(e) if code(&e) == ERROR_SERVICE_ALREADY_RUNNING.0 => {}
            Err(e) => return Err(format!("StartService: {e}")),
        }
        log("info", "install: service started");
        Ok(())
    }

    /// `--install-all <dir|->`: SudoVDA (unless `-`) + service. Exit code 0 only if both worked.
    pub fn install_all_main(dir: Option<String>) -> i32 {
        init_service_log();
        let mut ok = true;
        match dir.as_deref() {
            None => return 2,
            Some("-") => {}
            Some(d) => {
                log("info", &format!("install-all: installing SudoVDA from {d}"));
                match rv_host_win::sudovda::install(std::path::Path::new(d)) {
                    Ok(()) => log("info", "install-all: SudoVDA done"),
                    Err(e) => {
                        log("error", &format!("install-all: SudoVDA: {e}"));
                        ok = false;
                    }
                }
            }
        }
        match install_service() {
            Ok(()) => log("info", "install-all: service done"),
            Err(e) => {
                log("error", &format!("install-all: service: {e}"));
                ok = false;
            }
        }
        i32::from(!ok)
    }

    /// `--uninstall-service`: stop + delete the service.
    pub fn uninstall_main() -> i32 {
        let _ = rv_host_win::logfile::init("remoteview-service");
        let r = open_scm(SC_MANAGER_ALL_ACCESS).and_then(|scm| match open_service(&scm, SERVICE_ALL_ACCESS) {
            Ok(svc) => {
                if state_of(&svc).is_some_and(|s| s != SERVICE_STOPPED) {
                    stop_and_wait(&svc);
                }
                // SAFETY: valid handle.
                unsafe { DeleteService(svc.0) }.map_err(|e| format!("DeleteService: {e}"))
            }
            Err(e) if code(&e) == ERROR_SERVICE_DOES_NOT_EXIST.0 => Ok(()),
            Err(e) => Err(format!("OpenService: {e}")),
        });
        match r {
            Ok(()) => {
                log("info", "uninstall: done");
                0
            }
            Err(e) => {
                log("error", &format!("uninstall: {e}"));
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{bin_path_matches, quote_arg};
    use std::path::Path;

    #[test]
    fn quoting() {
        assert_eq!(quote_arg("--fps"), "--fps");
        assert_eq!(quote_arg(r"\\.\DISPLAY1"), r"\\.\DISPLAY1");
        assert_eq!(quote_arg(r"C:\Program Files\RemoteView.exe"), r#""C:\Program Files\RemoteView.exe""#);
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
    }

    #[test]
    fn bin_path_matching() {
        let p = Path::new(r"C:\Tools\RemoteView.exe");
        assert!(bin_path_matches(r"C:\Tools\RemoteView.exe --service", p));
        assert!(bin_path_matches(r#""C:\Tools\RemoteView.exe" --service"#, p));
        assert!(bin_path_matches(r"c:\tools\remoteview.exe --service", p));
        assert!(!bin_path_matches(r"C:\Other\RemoteView.exe --service", p));

        let spaced = Path::new(r"C:\Program Files\RemoteView\RemoteView.exe");
        assert!(bin_path_matches(r#""C:\Program Files\RemoteView\RemoteView.exe" --service"#, spaced));
        assert!(!bin_path_matches(r#""C:\Old\RemoteView.exe" --service"#, spaced));
    }

    #[test]
    fn preflight_and_watchdog_state_transitions() {
        use super::{should_relaunch_gui, worker_hung, PreflightStatus, WORKER_HANG_TIMEOUT};
        use std::time::Duration;

        let ok = PreflightStatus {
            service_installed: true,
            service_running: true,
            service_in_program_files: true,
            firewall_ok: true,
            vdd_ok: true,
            sas_policy_ok: true,
        };
        assert!(!ok.needs_uac_setup());
        assert!(ok.summary().contains("firewall_47800=true"));

        let missing_svc = PreflightStatus { service_installed: false, ..ok.clone() };
        assert!(missing_svc.needs_uac_setup());

        let legacy_loc = PreflightStatus { service_in_program_files: false, ..ok };
        assert!(legacy_loc.needs_uac_setup());

        assert!(!worker_hung(Duration::from_secs(14), WORKER_HANG_TIMEOUT));
        assert!(worker_hung(Duration::from_secs(15), WORKER_HANG_TIMEOUT));

        // GUI watchdog: relaunch only when user logged in, not updating/holding, not user-quit, not running.
        assert!(should_relaunch_gui(true, false, false, false, false));
        assert!(!should_relaunch_gui(false, false, false, false, false)); // Winlogon
        assert!(!should_relaunch_gui(true, true, false, false, false));  // updating
        assert!(!should_relaunch_gui(true, false, true, false, false));  // install_hold
        assert!(!should_relaunch_gui(true, false, false, true, false));  // explicit Quit
        assert!(!should_relaunch_gui(true, false, false, false, true));  // already running
    }
}
