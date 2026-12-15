//! ADB fallback: `adb reverse` + TCP.
//!
//! The tablet app connects to its own `127.0.0.1:47810`; adb tunnels that to
//! the host, where [`listen_and_accept`] is waiting. Requires USB debugging
//! enabled on the tablet and `adb` on PATH.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::{LinkError, Result, UsbDatagramLink, ADB_PORT};

fn run_adb(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("adb");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: prevent console window flash when polling/probing adb.
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .output()
        .map_err(|e| LinkError::Adb(format!("cannot run adb: {e}")))?;
    if !out.status.success() {
        return Err(LinkError::Adb(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_adb_devices_has_ready(stdout: &str) -> bool {
    stdout
        .lines()
        .skip(1)
        .any(|l| l.split_whitespace().nth(1) == Some("device"))
}

/// True if `adb` runs and lists at least one device in state `device`.
pub fn device_present() -> bool {
    run_adb(&["devices"])
        .map(|s| parse_adb_devices_has_ready(&s))
        .unwrap_or(false)
}

/// `adb reverse tcp:PORT tcp:PORT`.
pub fn reverse(port: u16) -> Result<()> {
    let spec = format!("tcp:{port}");
    run_adb(&["reverse", &spec, &spec]).map(|_| ())
}

pub fn remove_reverse(port: u16) -> Result<()> {
    run_adb(&["reverse", "--remove", &format!("tcp:{port}")]).map(|_| ())
}

use std::sync::Mutex;

static PERSISTENT_LISTENER: Mutex<Option<(u16, TcpListener)>> = Mutex::new(None);

fn configure_accepted(s: TcpStream) -> Result<UsbDatagramLink> {
    s.set_nonblocking(false)?;
    UsbDatagramLink::from_tcp(s)
}

fn ensure_persistent_listener(port: u16) -> Result<()> {
    let mut guard = PERSISTENT_LISTENER.lock().unwrap_or_else(|e| e.into_inner());
    let needs_bind = guard.as_ref().is_none_or(|(p, _)| *p != port);
    if needs_bind {
        let l = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))?;
        l.set_nonblocking(true)?;
        *guard = Some((port, l));
    }
    Ok(())
}

/// Ensures the persistent local TCP listener on `127.0.0.1:ADB_PORT` is bound
/// before any AOA probing or fallback starts so `adbd` never hits Windows' 2 s
/// loopback `WSAECONNREFUSED` (`đầu kia đã đóng`) while the host probes AOA.
pub fn ensure_listener() -> Result<()> {
    ensure_persistent_listener(ADB_PORT)
}

/// Ensures the persistent listener is bound and arms `adb reverse tcp:ADB_PORT`
/// without blocking on `accept`. Safe to call from a background thread when AOA
/// is silent so Android's ADB fallback connects cleanly on the very first try.
pub fn arm_reverse() -> Result<()> {
    ensure_persistent_listener(ADB_PORT)?;
    reverse(ADB_PORT)
}

/// Removes `adb reverse tcp:PORT` and drops any cached persistent listener for `port`.
pub fn remove_reverse_and_close(port: u16) -> Result<()> {
    let mut guard = PERSISTENT_LISTENER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|(p, _)| *p == port) {
        *guard = None;
    }
    drop(guard);
    remove_reverse(port)
}

/// Non-blocking check on the persistent `127.0.0.1:ADB_PORT` listener: if the Android client
/// has already connected through `adb reverse`, accepts and wraps it immediately without
/// running `adb` or closing the listener.
pub fn accept_pending() -> Result<Option<UsbDatagramLink>> {
    let mut guard = PERSISTENT_LISTENER.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, l)) = guard.as_ref() else {
        return Ok(None);
    };
    match l.accept() {
        Ok((s, _)) => Ok(Some(configure_accepted(s)?)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => {
            *guard = None;
            Err(e.into())
        }
    }
}

fn accept_persistent_with_timeout(port: u16, timeout: Duration) -> Result<TcpStream> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let mut guard = PERSISTENT_LISTENER.lock().unwrap_or_else(|e| e.into_inner());
            let Some((p, l)) = guard.as_ref() else {
                return Err(LinkError::Closed);
            };
            if *p != port {
                return Err(LinkError::Closed);
            }
            match l.accept() {
                Ok((s, _)) => {
                    s.set_nonblocking(false)?;
                    return Ok(s);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => {
                    *guard = None;
                    return Err(e.into());
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(LinkError::Io(std::io::ErrorKind::TimedOut.into()));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn accept_with_timeout(l: TcpListener, timeout: Duration) -> Result<TcpStream> {
    l.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        match l.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false)?;
                return Ok(s);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(LinkError::Io(std::io::ErrorKind::TimedOut.into()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Listen on 127.0.0.1:`port` and accept one connection within `timeout`.
pub fn listen_and_accept(port: u16, timeout: Duration) -> Result<TcpStream> {
    let l = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))?;
    accept_with_timeout(l, timeout)
}

/// Full fallback: keep a persistent local TCP listener bound on `127.0.0.1:ADB_PORT` across
/// probe cycles so `adbd`'s reverse-forwarded connections are NEVER aborted (`EOF` / `RST`)
/// when an earlier accept window expires or while AOA is being probed.
pub fn connect(timeout: Duration) -> Result<UsbDatagramLink> {
    ensure_persistent_listener(ADB_PORT)?;
    if let Some(link) = accept_pending()? {
        return Ok(link);
    }
    reverse(ADB_PORT)?;
    if let Some(link) = accept_pending()? {
        return Ok(link);
    }
    configure_accepted(accept_persistent_with_timeout(ADB_PORT, timeout)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_adb_devices_handles_ready_offline_unauthorized_and_empty() {
        assert!(!parse_adb_devices_has_ready("List of devices attached\n\n"));
        assert!(!parse_adb_devices_has_ready(
            "List of devices attached\nR52Y106D7TR\tunauthorized\n"
        ));
        assert!(!parse_adb_devices_has_ready(
            "List of devices attached\nR52Y106D7TR\toffline\n"
        ));
        assert!(!parse_adb_devices_has_ready(
            "List of devices attached\nmydevice\toffline\n"
        ));
        assert!(parse_adb_devices_has_ready(
            "List of devices attached\nR52Y106D7TR\tdevice\n"
        ));
    }

    #[test]
    fn persistent_listener_survives_accept_timeout_without_dropping_queued_client() {
        let _tl = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let l = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let port = l.local_addr().unwrap().port();
        l.set_nonblocking(true).unwrap();
        {
            let mut guard = PERSISTENT_LISTENER.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some((port, l));
        }
        // First wait times out, keeping the listener alive in PERSISTENT_LISTENER.
        let err = accept_persistent_with_timeout(port, Duration::from_millis(30));
        assert!(err.is_err());

        // Client connects AFTER timeout (simulating adbd holding tunnel while host polls AOA).
        let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).unwrap();
        std::io::Write::write_all(&mut client, &[0, 0, 0, 4, b'p', b'i', b'n', b'g']).unwrap();

        // Next poll picks up the live connection with zero EOF!
        let accepted = accept_persistent_with_timeout(port, Duration::from_millis(200)).unwrap();
        let link = configure_accepted(accepted).unwrap();
        let msg = link.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(msg, b"ping");

        // Second client connects right after first disconnects; listener is STILL alive.
        drop(link);
        drop(client);
        let mut client2 = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port))).unwrap();
        std::io::Write::write_all(&mut client2, &[0, 0, 0, 4, b'p', b'o', b'n', b'g']).unwrap();
        let accepted2 = accept_persistent_with_timeout(port, Duration::from_millis(200)).unwrap();
        let link2 = configure_accepted(accepted2).unwrap();
        let msg2 = link2.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(msg2, b"pong");

        let mut guard = PERSISTENT_LISTENER.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|(p, _)| *p == port) {
            *guard = None;
        }
    }
}

