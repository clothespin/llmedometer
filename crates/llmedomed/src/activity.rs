//! Socket-level activity source (Linux): the host-specific half of
//! `llmedometer_core::active`.
//!
//! * `resolve_peers` — DNS-resolve each provider's activity hosts into a
//!   `(ip, port) → provider id` table, dropping local/LAN endpoints. Re-run
//!   periodically (CDN answers rotate).
//! * `dump_sockets` — one netlink `sock_diag` dump of established TCP sockets
//!   (v4 + v6) with `TCP_INFO`, reduced to peer + idle time. Unprivileged:
//!   the kernel reports every socket in our network namespace.
//! * `Sampler` — owns the peer table and its refresh schedule; `active_ids`
//!   is what the watch loop calls each tick.
//!
//! Our own sockets to the usage endpoints (the poll itself) would register as
//! activity on the same hosts, so `dump_sockets` skips sockets whose inode
//! belongs to this process (read from `/proc/self/fd`).

use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use llmedometer_core::active::{self, PeerEntry, SocketObs};
use netlink_packet_core::{
    NetlinkHeader, NetlinkMessage, NetlinkPayload, NLM_F_DUMP, NLM_F_REQUEST,
};
use netlink_packet_sock_diag::{
    constants::{AF_INET, AF_INET6, IPPROTO_TCP},
    inet::{nlas::Nla, ExtensionFlags, InetRequest, SocketId, StateFlags},
    SockDiagMessage,
};
use netlink_sys::{protocols::NETLINK_SOCK_DIAG, Socket, SocketAddr};

/// Default "recently used" window: data moved on a provider socket within
/// this many milliseconds ⇒ active. Long enough to bridge the gaps between
/// streamed tokens and the model "thinking" — and to survive the human
/// round-trip of reading a reply before glancing back up at the bar — while
/// still going quiet soon after a reply ends.
pub const DEFAULT_WINDOW_MS: u64 = 30_000;

/// How often the DNS table is refreshed.
const RESOLVE_EVERY: Duration = Duration::from_secs(300);

/// Resolve `(id, host, port)` targets to peer entries. Local/LAN hosts and
/// addresses are dropped (never metered). Resolution failures are skipped
/// silently — an unreachable host simply produces no signal.
pub fn resolve_peers(targets: &[(String, String, u16)]) -> Vec<PeerEntry> {
    let mut out = Vec::new();
    for (id, host, port) in targets {
        if active::is_local_host(host) {
            continue;
        }
        let Ok(addrs) = (host.as_str(), *port).to_socket_addrs() else {
            continue;
        };
        for a in addrs {
            let ip = active::normalize_ip(a.ip());
            if active::is_local_ip(&ip) {
                continue;
            }
            let e = PeerEntry {
                ip,
                port: *port,
                id: id.clone(),
            };
            if !out.contains(&e) {
                out.push(e);
            }
        }
    }
    out
}

/// Socket inodes owned by this process, so the meter's own polling never
/// counts as user activity.
fn own_socket_inodes() -> HashSet<u32> {
    let mut out = HashSet::new();
    let Ok(rd) = std::fs::read_dir("/proc/self/fd") else {
        return out;
    };
    for entry in rd.flatten() {
        if let Ok(target) = std::fs::read_link(entry.path()) {
            let t = target.to_string_lossy();
            if let Some(rest) = t.strip_prefix("socket:[") {
                if let Some(num) = rest.strip_suffix(']') {
                    if let Ok(n) = num.parse::<u32>() {
                        out.insert(n);
                    }
                }
            }
        }
    }
    out
}

/// Dump established TCP sockets (both families) with their idle time.
pub fn dump_sockets() -> std::io::Result<Vec<SocketObs>> {
    let own = own_socket_inodes();
    let mut out = Vec::new();
    for family in [AF_INET, AF_INET6] {
        dump_family(family, &own, &mut out)?;
    }
    Ok(out)
}

fn dump_family(family: u8, own: &HashSet<u32>, out: &mut Vec<SocketObs>) -> std::io::Result<()> {
    let mut socket = Socket::new(NETLINK_SOCK_DIAG)?;
    socket.bind_auto()?;
    socket.connect(&SocketAddr::new(0, 0))?;

    let socket_id = if family == AF_INET6 {
        SocketId::new_v6()
    } else {
        SocketId::new_v4()
    };
    let mut hdr = NetlinkHeader::default();
    hdr.flags = NLM_F_REQUEST | NLM_F_DUMP;
    let mut packet = NetlinkMessage::new(
        hdr,
        SockDiagMessage::InetRequest(InetRequest {
            family,
            protocol: IPPROTO_TCP,
            extensions: ExtensionFlags::INFO,
            states: StateFlags::ESTABLISHED,
            socket_id,
        })
        .into(),
    );
    packet.finalize();
    let mut buf = vec![0u8; packet.header.length as usize];
    packet.serialize(&mut buf[..]);
    socket.send(&buf[..], 0)?;

    let mut rx = vec![0u8; 1 << 16];
    loop {
        let size = socket.recv(&mut &mut rx[..], 0)?;
        if size == 0 {
            return Ok(());
        }
        let mut off = 0;
        while off < size {
            let msg = <NetlinkMessage<SockDiagMessage>>::deserialize(&rx[off..])
                .map_err(|e| std::io::Error::other(format!("netlink decode: {e}")))?;
            match msg.payload {
                NetlinkPayload::InnerMessage(SockDiagMessage::InetResponse(r)) => {
                    if !own.contains(&r.header.inode) {
                        let idle = r.nlas.iter().find_map(|n| match n {
                            Nla::TcpInfo(ti) => {
                                Some(ti.last_data_sent.min(ti.last_data_recv) as u64)
                            }
                            _ => None,
                        });
                        if let Some(idle_ms) = idle {
                            out.push(SocketObs {
                                peer: r.header.socket_id.destination_address,
                                peer_port: r.header.socket_id.destination_port,
                                idle_ms,
                            });
                        }
                    }
                }
                NetlinkPayload::Done(_) => return Ok(()),
                NetlinkPayload::Error(e) => {
                    return Err(std::io::Error::other(format!("sock_diag: {e}")));
                }
                _ => {}
            }
            if msg.header.length == 0 {
                break;
            }
            off += msg.header.length as usize;
        }
    }
}

/// Owns the resolved peer table and refreshes it on a schedule.
pub struct Sampler {
    targets: Vec<(String, String, u16)>,
    peers: Vec<PeerEntry>,
    resolved_at: Option<Instant>,
    pub window_ms: u64,
    warned: bool,
}

impl Sampler {
    pub fn new(targets: Vec<(String, String, u16)>, window_ms: u64) -> Self {
        Self {
            targets,
            peers: Vec::new(),
            resolved_at: None,
            window_ms,
            warned: false,
        }
    }

    fn refresh_peers_if_due(&mut self) {
        let due = match self.resolved_at {
            None => true,
            Some(t) => t.elapsed() >= RESOLVE_EVERY,
        };
        if due {
            let fresh = resolve_peers(&self.targets);
            // Keep the previous table across a transient DNS failure.
            if !fresh.is_empty() || self.peers.is_empty() {
                self.peers = fresh;
            }
            self.resolved_at = Some(Instant::now());
        }
    }

    /// Provider ids with socket activity inside the window. A failed socket
    /// dump yields an empty set (no signal ≠ crash) and warns once.
    pub fn active_ids(&mut self) -> BTreeSet<String> {
        self.refresh_peers_if_due();
        match dump_sockets() {
            Ok(socks) => active::active_ids(&self.peers, &socks, self.window_ms),
            Err(e) => {
                if !self.warned {
                    eprintln!(
                        "llmedomed: activity signal unavailable ({e}); continuing without it"
                    );
                    self.warned = true;
                }
                BTreeSet::new()
            }
        }
    }

    /// Same as `active_ids` but ordered by most-recent activity — the order
    /// the state file's `active` list uses, so `active[0]` is the provider
    /// actually in use right now.
    pub fn active_order(&mut self) -> Vec<String> {
        self.refresh_peers_if_due();
        match dump_sockets() {
            Ok(socks) => active::active_order(&self.peers, &socks, self.window_ms),
            Err(e) => {
                if !self.warned {
                    eprintln!(
                        "llmedomed: activity signal unavailable ({e}); continuing without it"
                    );
                    self.warned = true;
                }
                Vec::new()
            }
        }
    }

    /// The resolved peer IPs (for `--doctor`-style diagnostics).
    pub fn peer_ips(&mut self) -> Vec<(String, IpAddr, u16)> {
        self.refresh_peers_if_due();
        self.peers
            .iter()
            .map(|p| (p.id.clone(), p.ip, p.port))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_targets_are_dropped_without_dns() {
        let t = vec![
            ("x".to_string(), "localhost".to_string(), 8080u16),
            ("y".to_string(), "127.0.0.1".to_string(), 1234),
            ("z".to_string(), "192.168.1.9".to_string(), 11434),
        ];
        assert!(resolve_peers(&t).is_empty());
    }

    #[test]
    fn dump_sockets_runs_unprivileged() {
        // Must not error on a normal Linux user session; the result may be
        // empty on a box with no established TCP connections.
        let r = dump_sockets();
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn own_sockets_are_excluded() {
        // Open a loopback connection from this process; it must not appear.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = std::net::TcpStream::connect(addr).unwrap();
        let (_server, _) = listener.accept().unwrap();
        let socks = dump_sockets().unwrap();
        assert!(
            !socks
                .iter()
                .any(|s| s.peer_port == addr.port() && s.peer.is_loopback()),
            "own loopback socket leaked into the dump"
        );
    }
}
