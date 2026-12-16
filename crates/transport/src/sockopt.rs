//! Best-effort UDP socket tuning for the high-bitrate video path (host side).

use socket2::SockRef;

/// Wi-Fi WMM "video"/EF-ish DSCP marking (ignored by many Windows setups without a QoS policy).
pub const DSCP_EF_TOS: u32 = 0xB8;
/// Recommended UDP kernel buffer size (4 MiB) to absorb 2800x1752 IDR bursts without drops.
pub const DEFAULT_UDP_BUF_BYTES: usize = 4 * 1024 * 1024;

/// Result of [`tune_udp`], for one log line.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tuned {
    pub send_buf: usize,
    pub recv_buf: usize,
    pub tos_ok: bool,
}

#[cfg(unix)]
pub fn tune_udp<S: std::os::fd::AsFd>(sock: &S, buf_bytes: usize) -> Tuned {
    tune(SockRef::from(sock), buf_bytes)
}

#[cfg(windows)]
pub fn tune_udp<S: std::os::windows::io::AsSocket>(sock: &S, buf_bytes: usize) -> Tuned {
    tune(SockRef::from(sock), buf_bytes)
}

fn set_with_fallback(target: usize, mut set: impl FnMut(usize) -> std::io::Result<()>) {
    let target = if target == 0 { DEFAULT_UDP_BUF_BYTES } else { target };
    let candidates = [
        target,
        target / 2,
        2 * 1024 * 1024,
        1024 * 1024,
        512 * 1024,
        256 * 1024,
    ];
    for sz in candidates {
        if sz > 0 && set(sz).is_ok() {
            break;
        }
    }
}

fn tune(s: SockRef<'_>, buf_bytes: usize) -> Tuned {
    set_with_fallback(buf_bytes, |sz| s.set_send_buffer_size(sz));
    set_with_fallback(buf_bytes, |sz| s.set_recv_buffer_size(sz));
    let tos_ok = s.set_tos(DSCP_EF_TOS).is_ok();
    Tuned {
        send_buf: s.send_buffer_size().unwrap_or(0),
        recv_buf: s.recv_buffer_size().unwrap_or(0),
        tos_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunes_a_loopback_socket() {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let t = tune_udp(&s, DEFAULT_UDP_BUF_BYTES);
        assert!(t.send_buf > 0 && t.recv_buf > 0);
    }
}
