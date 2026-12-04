//! Best-effort UDP socket tuning for the high-bitrate video path (host side).

use socket2::SockRef;

/// Wi-Fi WMM "video"/EF-ish DSCP marking (ignored by many Windows setups without a QoS policy).
pub const DSCP_EF_TOS: u32 = 0xB8;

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

fn tune(s: SockRef<'_>, buf_bytes: usize) -> Tuned {
    let _ = s.set_send_buffer_size(buf_bytes);
    let _ = s.set_recv_buffer_size(buf_bytes);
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
        let t = tune_udp(&s, 1 << 20);
        assert!(t.send_buf > 0 && t.recv_buf > 0);
    }
}
