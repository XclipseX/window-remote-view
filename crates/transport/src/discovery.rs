//! LAN discovery: the host periodically announces itself via UDP broadcast and
//! multicast; clients listen and keep a peer list.
//!
//! TODO: add mDNS/DNS-SD (`_remotedesk._udp.local.`) so Android `NsdManager` and
//! Windows `DnsServiceRegister` can find hosts without this custom beacon.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::net::UdpSocket;

pub const DISCOVERY_PORT: u16 = 47800;
pub const MULTICAST_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 77);
pub const MAGIC: [u8; 4] = *b"RVD1";
pub const MAX_NAME_LEN: usize = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DiscoveryError {
    #[error("bad magic or truncated packet")]
    Malformed,
    #[error("host name too long")]
    NameTooLong,
}

/// Marker byte of the optional extension block that follows the name.
pub const EXT_MARKER: u8 = 0xE1;
/// Extension flag: LAN pairing is PIN-less ("open", fixed code) on this host.
pub const FLAG_OPEN_PAIRING: u8 = 0x01;
/// Max IPv4 addresses carried in the extension block.
pub const MAX_EXT_IPS: usize = 8;

/// Beacon payload: `magic(4) | host_id(16) | port(2 BE) | name_len(1) | name(utf8)` followed by an
/// optional extension block (older receivers ignore trailing bytes, older senders omit it):
/// `0xE1 | flags(1) | build(4 BE) | n_ips(1) | ipv4(4) * n_ips`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Announce {
    pub host_id: [u8; 16],
    pub name: String,
    /// Port the host listens on for the media/session transport.
    pub port: u16,
    /// `FLAG_*` bits (pairing mode ...). 0 when the sender has no extension block.
    pub flags: u8,
    /// First 32 bits of the host build's git sha (0 = unknown).
    pub build: u32,
    /// IPv4 addresses of the host (all usable adapters, the sending adapter first).
    pub ips: Vec<Ipv4Addr>,
}

impl Announce {
    pub fn encode(&self) -> Result<Vec<u8>, DiscoveryError> {
        let name = self.name.as_bytes();
        if name.len() > MAX_NAME_LEN {
            return Err(DiscoveryError::NameTooLong);
        }
        let mut v = Vec::with_capacity(23 + name.len() + 7 + 4 * self.ips.len());
        v.extend_from_slice(&MAGIC);
        v.extend_from_slice(&self.host_id);
        v.extend_from_slice(&self.port.to_be_bytes());
        v.push(name.len() as u8);
        v.extend_from_slice(name);
        let ips = &self.ips[..self.ips.len().min(MAX_EXT_IPS)];
        v.push(EXT_MARKER);
        v.push(self.flags);
        v.extend_from_slice(&self.build.to_be_bytes());
        v.push(ips.len() as u8);
        for ip in ips {
            v.extend_from_slice(&ip.octets());
        }
        Ok(v)
    }

    pub fn decode(b: &[u8]) -> Result<Announce, DiscoveryError> {
        if b.len() < 23 || b[..4] != MAGIC {
            return Err(DiscoveryError::Malformed);
        }
        let n = b[22] as usize;
        if n > MAX_NAME_LEN || b.len() < 23 + n {
            return Err(DiscoveryError::Malformed);
        }
        let name = std::str::from_utf8(&b[23..23 + n]).map_err(|_| DiscoveryError::Malformed)?;
        let mut host_id = [0u8; 16];
        host_id.copy_from_slice(&b[4..20]);
        let mut a = Announce { host_id, name: name.to_string(), port: u16::from_be_bytes([b[20], b[21]]), ..Default::default() };
        // Optional extension block; a malformed/truncated one is ignored (the base beacon is valid).
        let ext = &b[23 + n..];
        if ext.len() >= 7 && ext[0] == EXT_MARKER {
            let cnt = ext[6] as usize;
            if cnt <= MAX_EXT_IPS && ext.len() >= 7 + 4 * cnt {
                a.flags = ext[1];
                a.build = u32::from_be_bytes([ext[2], ext[3], ext[4], ext[5]]);
                a.ips = (0..cnt).map(|i| Ipv4Addr::new(ext[7 + 4 * i], ext[8 + 4 * i], ext[9 + 4 * i], ext[10 + 4 * i])).collect();
            }
        }
        Ok(a)
    }
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub announce: Announce,
    /// Source IP of the beacon combined with the announced port.
    pub addr: SocketAddr,
    pub last_seen: Instant,
}

/// Peer list built from received beacons.
#[derive(Debug, Default)]
pub struct PeerList {
    peers: HashMap<[u8; 16], Peer>,
}

impl PeerList {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process a received datagram; returns true if it was a valid beacon.
    pub fn handle_packet(&mut self, data: &[u8], from: SocketAddr, now: Instant) -> bool {
        match Announce::decode(data) {
            Ok(a) => {
                let addr = SocketAddr::new(from.ip(), a.port);
                self.peers.insert(a.host_id, Peer { announce: a, addr, last_seen: now });
                true
            }
            Err(_) => false,
        }
    }

    pub fn prune(&mut self, now: Instant, ttl: Duration) {
        self.peers.retain(|_, p| now.saturating_duration_since(p.last_seen) <= ttl);
    }

    pub fn peers(&self) -> Vec<Peer> {
        let mut v: Vec<_> = self.peers.values().cloned().collect();
        v.sort_by(|a, b| a.announce.name.cmp(&b.announce.name));
        v
    }
}

/// Bind a reusable listening socket on `port` joined to the multicast group.
pub fn bind_listener(port: u16) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).into())?;
    // Multicast is best-effort: broadcast still works if the join fails.
    if let Err(e) = s.join_multicast_v4(&MULTICAST_GROUP, &Ipv4Addr::UNSPECIFIED) {
        tracing::debug!("multicast join failed: {e}");
    }
    UdpSocket::from_std(s.into())
}

/// Adapter names that never carry the tablet's Wi-Fi (Hyper-V/WSL switches, VPN/overlay
/// networks, VM host-only adapters, Bluetooth PAN, loopback pseudo adapters).
pub fn is_virtual_adapter(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "vethernet", "hyper-v", "wsl", "vmware", "vmnet", "virtualbox", "vbox", "host-only", "docker", "tailscale",
        "zerotier", "hamachi", "tap-windows", "tap-", "wireguard", "openvpn", "nordlynx", "proton", "bluetooth",
        "pseudo", "loopback", "teredo", "isatap", "6to4", "npcap", "kernel debug", "teamviewer",
    ]
    .iter()
    .any(|p| n.contains(p))
}

/// One adapter the host beacon is sent on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeaconIface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub prefix: u8,
    /// Subnet-directed broadcast (`ip | !mask`).
    pub broadcast: Ipv4Addr,
}

/// Up, non-loopback, non-link-local IPv4 adapters, real ones first (virtual adapters last, so
/// a machine with only virtual adapters still announces). `skip_virtual` drops them entirely
/// when at least one real adapter exists.
pub fn beacon_ifaces() -> Vec<BeaconIface> {
    let all = match if_addrs::get_if_addrs() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut real = Vec::new();
    let mut virt = Vec::new();
    for i in all {
        let if_addrs::IfAddr::V4(a) = &i.addr else { continue };
        if !i.is_oper_up() || a.ip.is_loopback() || a.ip.is_link_local() || a.ip.is_unspecified() {
            continue;
        }
        if matches!(crate::iface::classify(&i.name, std::net::IpAddr::V4(a.ip)), crate::iface::IfaceKind::Cellular) {
            continue;
        }
        let mask = u32::from(a.netmask);
        let bcast = Ipv4Addr::from(u32::from(a.ip) | !mask);
        let b = BeaconIface { name: i.name.clone(), ip: a.ip, prefix: a.prefixlen, broadcast: bcast };
        if is_virtual_adapter(&i.name) { virt.push(b) } else { real.push(b) }
    }
    if real.is_empty() { virt } else { real }
}

fn bind_beacon_socket(ip: Ipv4Addr) -> io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.bind(&SocketAddr::from(SocketAddrV4::new(ip, 0)).into())?;
    s.set_broadcast(true)?;
    let _ = s.set_multicast_if_v4(&ip);
    let _ = s.set_multicast_ttl_v4(1);
    s.set_nonblocking(true)?;
    Ok(s.into())
}

/// Host side: send beacons forever every `interval`. Each tick goes out on EVERY usable IPv4
/// adapter from a socket bound to that adapter (so the source IP is the adapter's own address):
/// to its subnet-directed broadcast, to 255.255.255.255 and to the multicast group. The adapter
/// list is re-read every 5 s (Wi-Fi roams, docks, VPN adapters come and go). The beacon carries
/// every host IPv4 so a client can pick the address on its own subnet.
pub async fn run_beacon(announce: Announce, interval: Duration, port: u16) -> io::Result<()> {
    announce.encode().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut socks: HashMap<Ipv4Addr, std::net::UdpSocket> = HashMap::new();
    let mut ifaces: Vec<BeaconIface> = Vec::new();
    let mut last_scan: Option<Instant> = None;
    let mut errs = 0u32;
    let mut tick = tokio::time::interval(interval);
    loop {
        tick.tick().await;
        if last_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            last_scan = Some(Instant::now());
            let now_ifaces = beacon_ifaces();
            if now_ifaces != ifaces {
                if now_ifaces.is_empty() {
                    tracing::warn!("LAN beacon: no usable IPv4 adapter (not connected to a network?)");
                }
                for i in &now_ifaces {
                    if !ifaces.contains(i) {
                        tracing::info!("LAN beacon: adapter {} {}/{} -> {}", i.name, i.ip, i.prefix, i.broadcast);
                    }
                }
                for i in &ifaces {
                    if !now_ifaces.contains(i) {
                        tracing::info!("LAN beacon: adapter {} {} removed", i.name, i.ip);
                    }
                }
                ifaces = now_ifaces;
                socks.retain(|ip, _| ifaces.iter().any(|i| i.ip == *ip));
            }
        }
        let all_ips: Vec<Ipv4Addr> = ifaces.iter().map(|i| i.ip).collect();
        for i in &ifaces {
            if !socks.contains_key(&i.ip) {
                match bind_beacon_socket(i.ip) {
                    Ok(s) => {
                        socks.insert(i.ip, s);
                    }
                    Err(e) => {
                        errs += 1;
                        if errs <= 3 || errs.is_multiple_of(60) {
                            tracing::warn!("LAN beacon: cannot bind adapter {} {}: {e}", i.name, i.ip);
                        }
                        continue;
                    }
                }
            }
            let mut a = announce.clone();
            a.ips = std::iter::once(i.ip).chain(all_ips.iter().copied().filter(|x| *x != i.ip)).collect();
            let Ok(payload) = a.encode() else { continue };
            let mut rebind = false;
            if let Some(sock) = socks.get(&i.ip) {
                for t in [i.broadcast, Ipv4Addr::BROADCAST, MULTICAST_GROUP] {
                    if let Err(e) = sock.send_to(&payload, SocketAddr::from((t, port))) {
                        if e.kind() != io::ErrorKind::WouldBlock {
                            tracing::debug!("beacon {} -> {t} failed: {e}", i.ip);
                            // The adapter may have changed (WSAENETUNREACH/HOSTUNREACH/EADDRNOTAVAIL, ...).
                            if matches!(e.raw_os_error(), Some(10051) | Some(10065) | Some(10049) | Some(101) | Some(113) | Some(99)) {
                                rebind = true;
                                break;
                            }
                        }
                    }
                }
            }
            if rebind {
                socks.remove(&i.ip);
            }
        }
    }
}

/// `(ip, prefix_len)` of this machine's up, non-loopback IPv4 addresses (client side: used to
/// pick the host address that lives on the same subnet as our Wi-Fi).
pub fn local_v4_nets() -> Vec<(Ipv4Addr, u8)> {
    match if_addrs::get_if_addrs() {
        Ok(v) => v
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() && !a.ip.is_link_local() => Some((a.ip, a.prefixlen)),
                _ => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u8) -> bool {
    let p = prefix.min(32);
    if p == 0 {
        return false;
    }
    let mask = u32::MAX << (32 - u32::from(p));
    u32::from(a) & mask == u32::from(b) & mask
}

/// Chooses the address to connect to: the beacon's source IP when it is on one of our subnets,
/// else any advertised host IP on one of our subnets, else the source IP.
/// `prefer` (the address chosen last time) is kept while it is still valid, so a host with two
/// adapters on our subnet does not flip between them on every beacon.
pub fn pick_host_ip(
    from: std::net::IpAddr,
    ips: &[Ipv4Addr],
    local: &[(Ipv4Addr, u8)],
    prefer: Option<std::net::IpAddr>,
) -> std::net::IpAddr {
    let on_net = |ip: Ipv4Addr| local.iter().any(|(l, p)| same_subnet(ip, *l, *p));
    if let Some(std::net::IpAddr::V4(p)) = prefer {
        if on_net(p) && (from == std::net::IpAddr::V4(p) || ips.contains(&p)) {
            return std::net::IpAddr::V4(p);
        }
    }
    if let std::net::IpAddr::V4(f) = from {
        if on_net(f) {
            return from;
        }
    }
    ips.iter().copied().find(|ip| on_net(*ip)).map(std::net::IpAddr::V4).unwrap_or(from)
}

/// Client side: receive beacons into `list` until the socket errors.
pub async fn run_listener(
    sock: &UdpSocket,
    list: &std::sync::Mutex<PeerList>,
) -> io::Result<()> {
    let mut buf = [0u8; 256];
    loop {
        let (n, from) = sock.recv_from(&mut buf).await?;
        list.lock().unwrap_or_else(|e| e.into_inner()).handle_packet(&buf[..n], from, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ann() -> Announce {
        Announce {
            host_id: [7; 16],
            name: "DESKTOP-ÄB".into(),
            port: 47900,
            flags: FLAG_OPEN_PAIRING,
            build: 0xdead_beef,
            ips: vec![Ipv4Addr::new(192, 168, 1, 7), Ipv4Addr::new(10, 0, 0, 2)],
        }
    }

    #[test]
    fn old_beacon_without_extension_still_decodes() {
        let mut b = ann().encode().unwrap();
        b.truncate(23 + "DESKTOP-ÄB".len());
        let a = Announce::decode(&b).unwrap();
        assert_eq!((a.flags, a.build, a.ips.len()), (0, 0, 0));
        assert_eq!(a.port, 47900);
    }

    #[test]
    fn truncated_extension_is_ignored() {
        let mut b = ann().encode().unwrap();
        b.truncate(b.len() - 3);
        let a = Announce::decode(&b).unwrap();
        assert!(a.ips.is_empty());
    }

    #[test]
    fn picks_address_on_our_subnet() {
        let local = [(Ipv4Addr::new(192, 168, 1, 50), 24)];
        let from: std::net::IpAddr = "172.28.0.1".parse().unwrap();
        let ips = [Ipv4Addr::new(172, 28, 0, 1), Ipv4Addr::new(192, 168, 1, 7)];
        assert_eq!(pick_host_ip(from, &ips, &local, None), "192.168.1.7".parse::<std::net::IpAddr>().unwrap());
        let from2: std::net::IpAddr = "192.168.1.9".parse().unwrap();
        assert_eq!(pick_host_ip(from2, &ips, &local, None), from2);
        assert_eq!(pick_host_ip(from, &[], &local, None), from);
        let two = [Ipv4Addr::new(192, 168, 1, 7), Ipv4Addr::new(192, 168, 1, 8)];
        let a: std::net::IpAddr = "192.168.1.7".parse().unwrap();
        assert_eq!(pick_host_ip("192.168.1.8".parse().unwrap(), &two, &local, Some(a)), a);
    }

    #[test]
    fn virtual_adapters_are_recognised() {
        assert!(is_virtual_adapter("vEthernet (Default Switch)"));
        assert!(is_virtual_adapter("VMware Network Adapter VMnet8"));
        assert!(!is_virtual_adapter("Wi-Fi"));
        assert!(!is_virtual_adapter("Ethernet"));
    }

    #[test]
    fn roundtrip() {
        let b = ann().encode().unwrap();
        assert_eq!(Announce::decode(&b).unwrap(), ann());
    }

    #[test]
    fn rejects_garbage() {
        assert!(Announce::decode(b"nope").is_err());
        let mut b = ann().encode().unwrap();
        b[0] = b'X';
        assert!(Announce::decode(&b).is_err());
        let mut b = ann().encode().unwrap();
        b.truncate(25);
        assert!(Announce::decode(&b).is_err());
        let long = Announce { name: "x".repeat(65), ..ann() };
        assert_eq!(long.encode(), Err(DiscoveryError::NameTooLong));
    }

    #[test]
    fn peer_list_updates_and_prunes() {
        let mut l = PeerList::new();
        let t = Instant::now();
        let from: SocketAddr = "192.168.1.5:5555".parse().unwrap();
        assert!(l.handle_packet(&ann().encode().unwrap(), from, t));
        assert!(!l.handle_packet(b"junk", from, t));
        assert!(l.handle_packet(&ann().encode().unwrap(), from, t));
        let p = l.peers();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].addr, "192.168.1.5:47900".parse().unwrap());
        l.prune(t + Duration::from_secs(10), Duration::from_secs(5));
        assert!(l.peers().is_empty());
    }
}
