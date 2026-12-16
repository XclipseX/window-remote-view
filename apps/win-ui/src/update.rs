//! Update check + self-update from the `latest-build` GitHub release.
//!
//! CI embeds the commit SHA (`RV_BUILD_SHA`); the release body contains
//! "Bản build tự động từ commit <sha>". A different SHA means a newer build.

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_SHA: &str = match option_env!("RV_BUILD_SHA") {
    Some(s) => s,
    None => "dev",
};
pub const API_URL: &str = "https://api.github.com/repos/XclipseX/window-remote-view/releases/tags/latest-build";
pub const RELEASE_URL: &str = "https://github.com/XclipseX/window-remote-view/releases/tag/latest-build";
const ASSET_NAME: &str = "RemoteView.exe";
const MIN_EXE_SIZE: u64 = 1024 * 1024;
pub const OLD_NAME: &str = "RemoteView.old.exe";
const NEW_NAME: &str = "RemoteView.new.exe";

pub fn short_sha() -> &'static str {
    &BUILD_SHA[..BUILD_SHA.len().min(7)]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub sha: String,
    pub download_url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckResult {
    UpToDate,
    Available(UpdateInfo),
    /// Release page not reachable via the API (private repo -> 404).
    Inaccessible,
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum UpdateMsg {
    Checked { manual: bool, result: CheckResult },
    Progress { done: u64, total: u64 },
    Downloaded(PathBuf),
    /// Background stage text ("Đang kiểm tra…", "Đang dừng host…").
    Stage(String),
    /// New exe is in place and launched: the UI thread may exit now.
    Exit,
    Failed(String),
}

/// First 7..40 hex chars after "commit " in the release body.
pub fn parse_sha(body: &str) -> Option<String> {
    let i = body.find("commit ")? + "commit ".len();
    let sha: String = body[i..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    (sha.len() >= 7).then(|| sha.to_ascii_lowercase())
}

fn valid_sha256(s: &str) -> Option<String> {
    let s = s.trim();
    if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

/// Extracts the expected lowercase 64-hex SHA-256 digest for `asset_name`.
///
/// Checks the release body for `SHA256(<asset_name>): <64-hex>` (case-insensitive),
/// then falls back to GitHub API `asset["digest"]` (`"sha256:<64-hex>"`).
pub fn parse_sha256(body: &str, asset_name: &str, asset_digest: Option<&str>) -> Option<String> {
    let needle = format!("sha256({asset_name}):").to_ascii_lowercase();
    let lower = body.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find(&needle) {
        let start = offset + rel + needle.len();
        let token = body[start..].trim_start().split(|c: char| !c.is_ascii_hexdigit()).next().unwrap_or("");
        if let Some(hex) = valid_sha256(token) {
            return Some(hex);
        }
        offset = start;
    }
    if let Some(d) = asset_digest {
        let trimmed = d.trim();
        let hex = trimmed
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("sha256:"))
            .map(|_| &trimmed[7..])
            .unwrap_or(trimmed);
        if let Some(hex) = valid_sha256(hex) {
            return Some(hex);
        }
    }
    None
}

/// True when the host worker reports a build different from the GUI's. `host` = the `build` field
/// of its status event; `reporting` = that status really came from a worker (not a placeholder).
/// A missing field from a reporting worker means a build too old to know it. `dev` GUIs never warn.
pub fn host_build_mismatch(gui: &str, host: Option<&str>, reporting: bool) -> bool {
    if gui == "dev" || gui.is_empty() {
        return false;
    }
    match host {
        Some("unknown") | None => reporting,
        Some(h) => !sha_matches(gui, h),
    }
}

/// True if `remote` is a different commit than `local` (prefix-tolerant).
/// `dev` builds never report updates.
pub fn is_newer(local: &str, remote: &str) -> bool {
    if local == "dev" || local.is_empty() {
        return false;
    }
    let (l, r) = (local.to_ascii_lowercase(), remote.to_ascii_lowercase());
    !(l.starts_with(&r) || r.starts_with(&l))
}

pub fn evaluate(local: &str, release: &serde_json::Value) -> CheckResult {
    let body = release["body"].as_str().unwrap_or("");
    let Some(sha) = parse_sha(body) else {
        return CheckResult::Failed("không đọc được mã commit trong bản phát hành".into());
    };
    if !is_newer(local, &sha) {
        return CheckResult::UpToDate;
    }
    let asset = release["assets"].as_array().and_then(|a| a.iter().find(|x| x["name"] == ASSET_NAME));
    match asset.and_then(|a| {
        Some((
            a["browser_download_url"].as_str()?.to_string(),
            a["size"].as_u64().unwrap_or(0),
            parse_sha256(body, ASSET_NAME, a["digest"].as_str()),
        ))
    }) {
        Some((download_url, size, sha256)) => CheckResult::Available(UpdateInfo { sha, download_url, size, sha256 }),
        None => CheckResult::Failed("bản phát hành không có RemoteView.exe".into()),
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .user_agent("RemoteView-updater")
        .build()
        .into()
}

pub const COMPARE_URL: &str = "https://api.github.com/repos/XclipseX/window-remote-view/compare";

/// Relation of `remote` to `local` by git ancestry (`ahead`, `behind`, `identical`, `diverged`).
/// `None` when GitHub cannot tell (offline, rate limit, unknown commit).
fn compare_status(local: &str, remote: &str) -> Option<String> {
    let url = format!("{COMPARE_URL}/{local}...{remote}?per_page=1");
    let mut r = agent().get(&url).header("Accept", "application/vnd.github+json").call().ok()?;
    let v = r.body_mut().read_json::<serde_json::Value>().ok()?;
    v["status"].as_str().map(str::to_string)
}

/// A different sha is only an update when the release is really AHEAD of `local`: never offer
/// (or install) an older build than the one that is running.
fn release_is_ahead(local: &str, remote: &str) -> bool {
    !matches!(compare_status(local, remote).as_deref(), Some("behind" | "identical"))
}

pub fn check() -> CheckResult {
    let resp = agent().get(API_URL).header("Accept", "application/vnd.github+json").call();
    match resp {
        Ok(mut r) => match r.body_mut().read_json::<serde_json::Value>() {
            Ok(v) => match evaluate(BUILD_SHA, &v) {
                CheckResult::Available(i) if !release_is_ahead(BUILD_SHA, &i.sha) => CheckResult::UpToDate,
                other => other,
            },
            Err(e) => CheckResult::Failed(e.to_string()),
        },
        Err(ureq::Error::StatusCode(404 | 401 | 403)) => CheckResult::Inaccessible,
        Err(e) => CheckResult::Failed(e.to_string()),
    }
}

pub const SUMS_URL: &str = "https://github.com/XclipseX/window-remote-view/releases/download/latest-build/SHA256SUMS.txt";
/// Name of the service exe inside `%ProgramFiles%\\RemoteView`.
const SVC_NEW_NAME: &str = "RemoteViewSvc.new.exe";

/// Commit shas equal (prefix tolerant, case-insensitive).
pub fn sha_matches(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    !a.is_empty() && !b.is_empty() && (a.starts_with(&b) || b.starts_with(&a))
}

/// Digest of `asset` in a `sha256sum` style file (`<64-hex>  name` or `<64-hex> *name`).
pub fn sums_hash(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (h, n) = (it.next()?, it.next()?);
        (n.trim_start_matches('*') == asset).then(|| valid_sha256(h)).flatten()
    })
}

/// Downloads `info` to `dest` without UI, hashes it and checks it against the release body digest
/// and `SHA256SUMS.txt` (at least one must exist, every one that exists must match).
pub fn fetch_verified(info: &UpdateInfo, dest: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(dest);
    let run = || -> Result<(), String> {
        let mut resp = agent().get(&info.download_url).call().map_err(|e| e.to_string())?;
        let mut reader = resp.body_mut().as_reader();
        let mut f = std::fs::File::create(dest).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let (mut buf, mut done) = (vec![0u8; 64 * 1024], 0u64);
        loop {
            let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            hasher.update(&buf[..n]);
            done += n as u64;
        }
        f.flush().map_err(|e| e.to_string())?;
        drop(f);
        if info.size > 0 && done != info.size {
            return Err(format!("tải thiếu dữ liệu ({done}/{} byte)", info.size));
        }
        let actual = hex_encode(&hasher.finalize());
        let from_sums = agent()
            .get(SUMS_URL)
            .call()
            .ok()
            .and_then(|mut r| r.body_mut().read_to_string().ok())
            .and_then(|t| sums_hash(&t, ASSET_NAME));
        if info.sha256.is_none() && from_sums.is_none() {
            return Err("không có mã SHA-256 để kiểm tra (release body và SHA256SUMS.txt)".into());
        }
        verify_sha256(&actual, info.sha256.as_deref())?;
        verify_sha256(&actual, from_sums.as_deref())?;
        verify_exe(dest)
    };
    let r = run();
    if r.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    r
}

/// Outcome of a service self-update attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvcUpdate {
    UpToDate,
    Skipped(String),
    /// New exe is now in place; the caller must restart the process.
    Updated(String),
}

/// Runs in the SYSTEM service. Never copies anything from a user-writable folder: the new exe comes
/// from the GitHub `latest-build` release and must match its SHA-256. `gui_sha` = commit sha the
/// attached GUI reported; if the service already is that build nothing happens, otherwise (and for
/// the periodic check, `None`) it updates to the latest release when that is ahead of the service.
pub fn service_update(svc_exe: &Path, gui_sha: Option<&str>) -> Result<SvcUpdate, String> {
    if BUILD_SHA == "dev" {
        return Ok(SvcUpdate::Skipped("bản dev không tự cập nhật".into()));
    }
    if let Some(g) = gui_sha {
        if sha_matches(BUILD_SHA, g) {
            return Ok(SvcUpdate::UpToDate);
        }
    }
    let info = match check() {
        CheckResult::UpToDate => {
            // The service differs from the GUI yet the release is not ahead of the service: the
            // GUI is newer than (or unrelated to) the published build. Say so: the GUI then
            // reinstalls the service from its own exe instead of waiting for an update that never comes.
            return Ok(match gui_sha {
                Some(g) if !sha_matches(BUILD_SHA, g) => {
                    SvcUpdate::Skipped(format!("release latest-build không mới hơn dịch vụ ({}) nhưng GUI là {}; cần cài lại từ GUI", short_sha(), &g[..g.len().min(7)]))
                }
                _ => SvcUpdate::UpToDate,
            });
        }
        CheckResult::Inaccessible => return Ok(SvcUpdate::Skipped("không truy cập được release latest-build".into())),
        CheckResult::Failed(e) => return Err(e),
        CheckResult::Available(i) => i,
    };
    // The release may be newer than the GUI that asked (CI kept building): that is fine, the service
    // just must never go backwards (`check()` already returns UpToDate for an older/equal release).
    let new = svc_exe.with_file_name(SVC_NEW_NAME);
    fetch_verified(&info, &new)?;
    swap_files(svc_exe, &new)?;
    Ok(SvcUpdate::Updated(info.sha))
}

pub fn spawn_check(tx: Sender<UpdateMsg>, manual: bool, ctx: eframe::egui::Context) {
    std::thread::spawn(move || {
        let result = check();
        let _ = tx.send(UpdateMsg::Checked { manual, result });
        ctx.request_repaint();
    });
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Checks `actual_hex` against an optional expected SHA-256 digest.
pub fn verify_sha256(actual_hex: &str, expected: Option<&str>) -> Result<(), String> {
    if let Some(exp) = expected {
        if !actual_hex.eq_ignore_ascii_case(exp) {
            return Err(format!("sai mã kiểm tra SHA-256 (nhận {actual_hex}, mong đợi {exp})"));
        }
    }
    Ok(())
}

/// `MZ` header and plausible size.
pub fn verify_exe(path: &Path) -> Result<(), String> {
    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len <= MIN_EXE_SIZE {
        return Err(format!("tệp tải về quá nhỏ ({len} byte)"));
    }
    let mut h = [0u8; 2];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut h)).map_err(|e| e.to_string())?;
    if &h != b"MZ" {
        return Err("tệp tải về không phải chương trình Windows (thiếu MZ)".into());
    }
    Ok(())
}

pub fn spawn_download(info: UpdateInfo, tx: Sender<UpdateMsg>, ctx: eframe::egui::Context) {
    std::thread::spawn(move || {
        let msg = match download(&info, &tx, &ctx) {
            Ok(p) => UpdateMsg::Downloaded(p),
            Err(e) => UpdateMsg::Failed(e),
        };
        let _ = tx.send(msg);
        ctx.request_repaint();
    });
}

fn download(info: &UpdateInfo, tx: &Sender<UpdateMsg>, ctx: &eframe::egui::Context) -> Result<PathBuf, String> {
    let dest = std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name(NEW_NAME))
        .unwrap_or_else(|| std::env::temp_dir().join("RemoteView-update.exe"));
    let _ = std::fs::remove_file(&dest);
    let mut resp = agent().get(&info.download_url).call().map_err(|e| e.to_string())?;
    let total = resp.body().content_length().unwrap_or(info.size);
    let mut reader = resp.body_mut().as_reader();
    let mut f = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let (mut buf, mut done, mut last) = (vec![0u8; 64 * 1024], 0u64, 0u64);
    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                drop(f);
                let _ = std::fs::remove_file(&dest);
                return Err(e.to_string());
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = f.write_all(&buf[..n]) {
            drop(f);
            let _ = std::fs::remove_file(&dest);
            return Err(e.to_string());
        }
        hasher.update(&buf[..n]);
        done += n as u64;
        if done - last > 256 * 1024 {
            last = done;
            let _ = tx.send(UpdateMsg::Progress { done, total });
            ctx.request_repaint();
        }
    }
    f.flush().map_err(|e| e.to_string())?;
    drop(f);
    let _ = tx.send(UpdateMsg::Progress { done, total: done });
    let _ = tx.send(UpdateMsg::Stage("Đang kiểm tra…".into()));
    ctx.request_repaint();
    if info.size > 0 && done != info.size {
        let _ = std::fs::remove_file(&dest);
        return Err(format!("tải thiếu dữ liệu ({done}/{} byte)", info.size));
    }
    let actual_sha256 = hex_encode(&hasher.finalize());
    let from_sums = agent()
        .get(SUMS_URL)
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .and_then(|t| sums_hash(&t, ASSET_NAME));
    if info.sha256.is_none() && from_sums.is_none() {
        let _ = std::fs::remove_file(&dest);
        return Err("không có mã SHA-256 để kiểm tra (release body và SHA256SUMS.txt)".into());
    }
    if let Err(e) = verify_sha256(&actual_sha256, info.sha256.as_deref())
        .and_then(|()| verify_sha256(&actual_sha256, from_sums.as_deref()))
    {
        let _ = std::fs::remove_file(&dest);
        return Err(e);
    }
    if let Err(e) = verify_exe(&dest) {
        let _ = std::fs::remove_file(&dest);
        return Err(e);
    }
    Ok(dest)
}

/// Rename the running exe to `RemoteView.old.exe`, put `new_exe` in its place
/// and return the path to relaunch. Rolls back on failure.
pub fn replace_self(new_exe: &Path) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| e.to_string())?;
    swap_files(&cur, new_exe)?;
    Ok(cur)
}

pub fn swap_files(cur: &Path, new_exe: &Path) -> Result<(), String> {
    let old = cur.with_file_name(OLD_NAME);
    let _ = std::fs::remove_file(&old);
    std::fs::rename(cur, &old).map_err(|e| format!("không đổi tên được tệp đang chạy: {e}"))?;
    let placed = std::fs::rename(new_exe, cur).or_else(|_| std::fs::copy(new_exe, cur).map(|_| ()));
    if let Err(e) = placed {
        let _ = std::fs::rename(&old, cur);
        return Err(format!("không ghi được bản mới: {e}"));
    }
    let _ = std::fs::remove_file(new_exe);
    Ok(())
}

/// Flag the relaunched exe is started with; the value is the old process id.
pub const AFTER_UPDATE_FLAG: &str = "--after-update";

/// Start the replaced exe detached from this process (own process group, no console, outside
/// any job object that would kill it when we exit). The new instance gets `--after-update <pid>`
/// so it waits for this process (and its single-instance mutex) to go away.
pub fn relaunch(exe: &Path, minimized: bool) -> Result<(), String> {
    let pid = std::process::id().to_string();
    let dir = exe.parent().map(|p| p.to_path_buf());
    let build = |flags: u32| {
        let mut c = std::process::Command::new(exe);
        c.arg(AFTER_UPDATE_FLAG).arg(&pid);
        if minimized {
            c.arg("--minimized");
        }
        if let Some(d) = &dir {
            c.current_dir(d);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(flags);
        }
        let _ = flags;
        c
    };
    // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB
    let full = 0x0000_0008 | 0x0000_0200 | 0x0100_0000;
    let basic = 0x0000_0008 | 0x0000_0200;
    let res = build(full).spawn().or_else(|e| {
        rv_host_win::logfile::write_line("warn", &format!("update: relaunch có breakaway lỗi ({e}), thử lại không breakaway"));
        build(basic).spawn()
    });
    match res {
        Ok(c) => {
            rv_host_win::logfile::write_line("info", &format!("update: đã spawn bản mới {} (pid {})", exe.display(), c.id()));
            Ok(())
        }
        Err(e) => {
            rv_host_win::logfile::write_line("error", &format!("update: relaunch thất bại: {e}"));
            Err(e.to_string())
        }
    }
}

/// `--after-update <old_pid>` handling at startup of the new instance: wait (max 10 s) until the
/// old process has exited. Returns `true` if the flag was present.
pub fn wait_for_old_process() -> bool {
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == AFTER_UPDATE_FLAG {
            if let Some(pid) = it.next().and_then(|v| v.parse::<u32>().ok()) {
                wait_pid_exit(pid, std::time::Duration::from_secs(10));
            }
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn wait_pid_exit(pid: u32, max: std::time::Duration) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, max.as_millis() as u32);
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
fn wait_pid_exit(_pid: u32, max: std::time::Duration) {
    let _ = max;
}

/// Delete the leftover `RemoteView.old.exe` from a previous self-update.
/// Returns `true` if `RemoteView.old.exe` existed at startup (meaning this launch
/// follows a self-update). Retries briefly in a background thread in case the
/// exiting parent process has not finished unmapping the old image yet.
pub fn cleanup_old() -> bool {
    let Ok(cur) = std::env::current_exe() else {
        return false;
    };
    let old = cur.with_file_name(OLD_NAME);
    if !old.exists() {
        return false;
    }
    if std::fs::remove_file(&old).is_err() {
        std::thread::spawn(move || {
            for _ in 0..5 {
                std::thread::sleep(std::time::Duration::from_millis(400));
                if std::fs::remove_file(&old).is_ok() || !old.exists() {
                    break;
                }
            }
        });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SAMPLE_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn host_build_mismatch_rules() {
        assert!(!host_build_mismatch("dev", Some("abc1234"), true));
        assert!(!host_build_mismatch("abcdef1234", Some("abcdef1"), true));
        assert!(host_build_mismatch("abcdef1234", Some("1234567"), true));
        assert!(host_build_mismatch("abcdef1234", None, true));
        assert!(!host_build_mismatch("abcdef1234", None, false));
    }

    #[test]
    fn sums_and_sha_helpers() {
        let h = "a".repeat(64);
        let sums = format!("{h}  RemoteView.exe\n{}  RemoteView.apk\n", "b".repeat(64));
        assert_eq!(sums_hash(&sums, "RemoteView.exe").as_deref(), Some(h.as_str()));
        assert_eq!(sums_hash(&format!("{h} *RemoteView.exe"), "RemoteView.exe").as_deref(), Some(h.as_str()));
        assert!(sums_hash(&sums, "other.exe").is_none());
        assert!(sha_matches("abcdef1234", "ABCDEF1"));
        assert!(!sha_matches("abcdef1", "1234567"));
        assert!(!sha_matches("", "abcdef1"));
    }

    #[test]
    fn sha_parse_and_compare() {
        let body = "Bản build tự động từ commit 68A502A1234567890abcdef.\n- RemoteView.apk";
        let sha = parse_sha(body).unwrap();
        assert_eq!(sha, "68a502a1234567890abcdef");
        assert!(!is_newer("68a502a", &sha));
        assert!(is_newer("1111111", &sha));
        assert!(!is_newer("dev", &sha));
        assert!(parse_sha("no sha here").is_none());
    }

    #[test]
    fn parse_sha256_body_and_digest() {
        let upper = SAMPLE_HASH.to_ascii_uppercase();
        let body = format!("Bản build tự động từ commit abcdef1.\n- SHA256(RemoteView.exe): {upper}\n");
        assert_eq!(parse_sha256(&body, ASSET_NAME, None).as_deref(), Some(SAMPLE_HASH));

        // Case-insensitive header and asset name
        let body_ci = format!("- sha256(remoteview.exe):  {SAMPLE_HASH}  ");
        assert_eq!(parse_sha256(&body_ci, ASSET_NAME, None).as_deref(), Some(SAMPLE_HASH));

        // Fallback to GitHub API asset digest
        let digest = format!("sha256:{upper}");
        assert_eq!(parse_sha256("no checksum here", ASSET_NAME, Some(&digest)).as_deref(), Some(SAMPLE_HASH));

        // Invalid hex in body falls back to valid asset digest
        let bad_body = "- SHA256(RemoteView.exe): not-a-real-hash\n";
        assert_eq!(parse_sha256(bad_body, ASSET_NAME, Some(&digest)).as_deref(), Some(SAMPLE_HASH));

        // Invalid lengths / non-hex rejected
        assert_eq!(parse_sha256("- SHA256(RemoteView.exe): deadbeef", ASSET_NAME, None), None);
        assert_eq!(parse_sha256("", ASSET_NAME, Some("sha256:1234")), None);
        assert_eq!(parse_sha256("", ASSET_NAME, Some("sha256:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz")), None);
        // 65 hex chars rejected
        let too_long = format!("- SHA256(RemoteView.exe): {SAMPLE_HASH}a");
        assert_eq!(parse_sha256(&too_long, ASSET_NAME, None), None);
    }

    #[test]
    fn evaluate_release() {
        let rel = json!({
            "body": format!("Bản build tự động từ commit abcdef1234.\n- SHA256(RemoteView.exe): {SAMPLE_HASH}"),
            "assets": [{
                "name": "RemoteView.exe",
                "browser_download_url": "https://x/RemoteView.exe",
                "size": 5000000
            }]
        });
        assert_eq!(evaluate("abcdef1", &rel), CheckResult::UpToDate);
        match evaluate("0000000", &rel) {
            CheckResult::Available(i) => {
                assert_eq!(i.download_url, "https://x/RemoteView.exe");
                assert_eq!(i.sha256.as_deref(), Some(SAMPLE_HASH));
            }
            o => panic!("{o:?}"),
        }
        let rel_digest = json!({
            "body": "Bản build tự động từ commit abcdef1234.",
            "assets": [{
                "name": "RemoteView.exe",
                "browser_download_url": "https://x/RemoteView.exe",
                "size": 5000000,
                "digest": format!("sha256:{SAMPLE_HASH}")
            }]
        });
        match evaluate("0000000", &rel_digest) {
            CheckResult::Available(i) => assert_eq!(i.sha256.as_deref(), Some(SAMPLE_HASH)),
            o => panic!("{o:?}"),
        }
        assert!(matches!(evaluate("0000000", &json!({"body": "x", "assets": []})), CheckResult::Failed(_)));
    }

    #[test]
    fn verify_and_swap() {
        let dir = std::env::temp_dir().join(format!("rv-upd-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cur, new) = (dir.join("RemoteView.exe"), dir.join("new.exe"));
        std::fs::write(&cur, b"old").unwrap();
        let mut good = vec![0u8; 2 * 1024 * 1024];
        good[..2].copy_from_slice(b"MZ");
        std::fs::write(&new, &good).unwrap();
        assert!(verify_exe(&new).is_ok());
        let actual = hex_encode(&Sha256::digest(&good));
        assert!(verify_sha256(&actual, Some(&actual)).is_ok());
        assert!(verify_sha256(&actual, Some(&actual.to_ascii_uppercase())).is_ok());
        assert!(verify_sha256(&actual, None).is_ok());
        assert!(verify_sha256(&actual, Some(SAMPLE_HASH)).is_err());
        std::fs::write(dir.join("bad.exe"), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        assert!(verify_exe(&dir.join("bad.exe")).is_err());
        std::fs::write(dir.join("small.exe"), b"MZ").unwrap();
        assert!(verify_exe(&dir.join("small.exe")).is_err());
        swap_files(&cur, &new).unwrap();
        assert_eq!(std::fs::metadata(&cur).unwrap().len(), good.len() as u64);
        assert_eq!(std::fs::read(dir.join(OLD_NAME)).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Runs OFF the UI thread: stop host (max 3 s, then abandoned), swap exe, relaunch, exit.
pub fn spawn_install(
    new_exe: PathBuf,
    host: Option<crate::host::HostProcess>,
    tx: Sender<UpdateMsg>,
    ctx: eframe::egui::Context,
) {
    std::thread::spawn(move || {
        let stage = |t: &str| {
            let _ = tx.send(UpdateMsg::Stage(t.into()));
            ctx.request_repaint();
        };
        if let Some(h) = host {
            stage("Đang dừng host…");
            // Dropping joins the supervisor; do it in a throw-away thread so a hang cannot block us.
            let (dtx, drx) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                h.detach(); // service worker keeps running; child process is stopped cleanly
                drop(h);
                let _ = dtx.send(());
            });
            let _ = drx.recv_timeout(std::time::Duration::from_secs(3));
        }
        stage("Đang thay thế bản cũ…");
        let exe = match replace_self(&new_exe) {
            Ok(e) => e,
            Err(e) => {
                let _ = tx.send(UpdateMsg::Failed(e));
                ctx.request_repaint();
                return;
            }
        };
        stage("Đang khởi động lại…");
        crate::service::mark_gui_updating();
        let minimized = std::env::args().any(|a| a == "--minimized");
        if let Err(e) = relaunch(&exe, minimized) {
            let _ = tx.send(UpdateMsg::Failed(format!("không mở lại được: {e}")));
            ctx.request_repaint();
            return;
        }
        let _ = tx.send(UpdateMsg::Exit);
        ctx.request_repaint();
        // If the UI thread is wedged it cannot handle Exit: leave on our own.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        std::process::exit(0);
    });
}
