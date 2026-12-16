//! tokio `UdpSocket` adapter.
//!
//! [`UdpIo`] sends through a non-blocking `std` socket that shares its file
//! descriptor with the tokio socket used for receiving (tokio's `try_send_to`
//! only works once readiness was observed, which a sync sink cannot await).

use std::io;
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::net::UdpSocket;

use crate::DatagramIo;

/// Peer address shared between the receive loop and the sender.
pub type SharedPeer = Arc<Mutex<Option<SocketAddr>>>;

/// Non-blocking datagram sender. Datagrams that would block are dropped (UDP
/// semantics; FEC covers them).
pub struct UdpIo {
    socket: StdUdpSocket,
    peer: SharedPeer,
    counters: Arc<UdpCounters>,
}

/// Send-side counters (benchmark / diagnostics).
#[derive(Debug, Default)]
pub struct UdpCounters {
    /// Datagrams handed to the socket successfully.
    pub sent: AtomicU64,
    /// `send_to` failed with `WouldBlock` (socket buffer full: datagram dropped).
    pub would_block: AtomicU64,
    /// Any other `send_to` error (e.g. network unreachable, message too long).
    pub errors: AtomicU64,
}

impl UdpIo {
    /// Bind `addr`; returns the sender and the tokio socket to `recv_from` on.
    /// `peer` is fixed for a client; a host passes `None` and stores the source
    /// of each received datagram into [`UdpIo::peer_handle`]. Must be called
    /// inside a tokio runtime.
    pub fn bind(addr: SocketAddr, peer: Option<SocketAddr>) -> io::Result<(Self, UdpSocket)> {
        let std_sock = StdUdpSocket::bind(addr)?;
        let _ = rv_transport::sockopt::tune_udp(&std_sock, rv_transport::sockopt::DEFAULT_UDP_BUF_BYTES);
        std_sock.set_nonblocking(true)?;
        let recv = UdpSocket::from_std(std_sock.try_clone()?)?;
        Ok((
            Self {
                socket: std_sock,
                peer: Arc::new(Mutex::new(peer)),
                counters: Arc::new(UdpCounters::default()),
            },
            recv,
        ))
    }

    pub fn peer_handle(&self) -> SharedPeer {
        self.peer.clone()
    }

    /// Shared send counters.
    pub fn counters(&self) -> Arc<UdpCounters> {
        self.counters.clone()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

impl DatagramIo for UdpIo {
    fn send(&mut self, buf: &[u8]) {
        let peer = *self.peer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = peer {
            match self.socket.send_to(buf, p) {
                Ok(_) => {
                    self.counters.sent.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.counters.would_block.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    self.counters.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}
