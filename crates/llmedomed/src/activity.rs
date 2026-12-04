//! Socket-level activity source (Linux): the host-specific half of
//! `llmedometer_core::active`.
//!
//! * `resolve_peers` — DNS-resolve each provider's activity hosts into a
//!   `(ip, port) → provider id` table, dropping local/LAN endpoints. Re-run
//!   periodically (CDN answers rotate).
//! * `dump_sockets` — one netlink `sock_diag` dump of established TCP sockets
//!   (v4 + v6) with `TCP_INFO`, reduced to peer + idle time + inode.
//!   Unprivileged: the kernel reports every socket in our network namespace.
//! * `excluded_owners` — maps a candidate socket inode to the `(pid, comm)`
//!   of the process holding it, when that process is a browser/UI shell whose
//!   traffic is not metered API use (matched on comm *and* exe basename; see
//!   `DEFAULT_EXCLUDED_PROCESSES`).
//! * `Sampler` — owns the peer table and its refresh schedule; `active_ids`
//!   is what the watch loop calls each tick.
//!
//! Our own sockets to the usage endpoints (the poll itself) would register as
//! activity on the same hosts, so `dump_sockets` skips sockets whose inode
//! belongs to this process (read from `/proc/self/fd`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use llmedometer_core::active::{self, ExcludedHit, PeerEntry, SocketObs};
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

/// How long a previously resolved IP survives *not* appearing in a fresh
/// resolution (D10.3): a DNS blip on one of five hosts must not silently drop
/// that provider from `active` for the next five minutes. Two cycles of grace,
/// then the address is forgotten.
const STALE_GRACE: Duration = Duration::from_secs(600);

/// Process names whose sockets never count as metered provider activity.
///
/// A browser holds long-lived HTTPS connections to CDN edges and exchanges a
/// few hundred bytes with them every tens of seconds — a keep-alive ping, a
/// console poll, a telemetry beat. At the transport layer that is
/// indistinguishable from an inference stream: same peer, same port, "data
/// moved 3 s ago". Worse, for an API-key provider the web console is not
/// billed against the balance at all, so counting it is simply wrong. The
/// sharpest case is DeepSeek: `platform.deepseek.com` and `api.deepseek.com`
/// resolve to the *same* CloudFront edge IP (`3.173.0.0/17` is AWS's published
/// CLOUDFRONT block), so one open console tab pins the icon to DeepSeek all
/// day and no hostname is available on the socket to tell them apart.
///
/// Matched against `/proc/<pid>/comm` **and** the `/proc/<pid>/exe` basename
/// (see [`process_is_excluded`]); comm is truncated to 15 bytes by the kernel,
/// and [`comm_matches`] treats a full-length comm as a prefix of the
/// configured name, so the readable long forms below still hit. Override with
/// `[activity] exclude_processes` in config or `--exclude-process`; an empty
/// list disables filtering (browser traffic counts again — right for anyone
/// who meters a *subscription* through the web app).
pub const DEFAULT_EXCLUDED_PROCESSES: &[&str] = &[
    "firefox",
    "firefox-bin",
    "firefox-esr",
    "thunderbird",
    "chrome",
    "chromium",
    "chromium-browser",
    "google-chrome",
    "chrome_crashpad_handler",
    "msedge",
    "microsoft-edge",
    "brave",
    "brave-browser",
    "vivaldi",
    "vivaldi-bin",
    "opera",
    "epiphany",
    "konqueror",
    "qutebrowser",
    "surf",
    "luakit",
    "midori",
    // Rendered web content inside another shell (WebKitGTK / WPE / Qt WebEngine).
    "WebContent",
    "WebKitWebProcess",
    "WebKitNetworkProcess",
    "QtWebEngineProcess",
];

/// `true` when a `/proc/<pid>/comm` value names one of the excluded processes.
///
/// Case-insensitive, and tolerant of the kernel's 15-byte comm truncation: a
/// comm that is exactly 15 bytes long is accepted as a prefix of the
/// configured name (`chromium-browse` for `chromium-browser`).
fn comm_matches(comm: &str, name: &str) -> bool {
    let comm = comm.trim().to_ascii_lowercase();
    let name = name.trim().to_ascii_lowercase();
    if comm.is_empty() || name.is_empty() {
        return false;
    }
    comm == name || (comm.chars().count() == 15 && name.starts_with(&comm))
}

/// `true` when a process is one of the excluded ones, judged from its
/// `/proc/<pid>/comm` and its executable basename (`/proc/<pid>/exe`).
///
/// Both are needed because browsers rename their child processes: Firefox's
/// content processes report `Isolated Web Co`, WebKitGTK's report
/// `Web Content`, and only the *main* process keeps the comm `firefox`. The
/// executable never lies (`/usr/lib/firefox/firefox`), so a socket held by a
/// renamed child — which is where the network actually lives in a multiprocess
/// browser — is still recognized. The exe is compared exactly (it is not
/// subject to the comm truncation).
fn process_is_excluded(comm: &str, exe_basename: Option<&str>, names: &[String]) -> bool {
    names.iter().any(|n| {
        comm_matches(comm, n)
            || exe_basename.map(|e| e.eq_ignore_ascii_case(n.trim())) == Some(true)
    })
}

/// The socket inode behind an fd link (`/proc/<pid>/fd/N` → `socket:[1234]`).
fn socket_inode(fd_path: &std::path::Path) -> Option<u32> {
    let target = std::fs::read_link(fd_path).ok()?;
    let t = target.to_string_lossy();
    let rest = t.strip_prefix("socket:[")?;
    rest.strip_suffix(']')?.parse().ok()
}

/// Which of `wanted` inodes are held by a process named in `names`, mapped to
/// `(pid, comm)`.
///
/// Cheap by construction: the `/proc` walk reads only `comm` and the `exe`
/// symlink per process (~10 ms on a desktop with ~700 processes), the
/// `/proc/<pid>/fd` walk runs only for the handful of processes whose name
/// matched, and it stops as soon as every wanted inode is attributed. Callers
/// reach it only when a socket already looks like provider traffic, so an idle
/// desktop never pays for it at all.
///
/// Sockets we cannot attribute (another user's process → `EACCES` on its fd
/// directory) are *not* reported here, i.e. they still count as activity:
/// losing a real signal is worse than a rare false positive from a process we
/// cannot see.
fn excluded_owners(wanted: &HashSet<u32>, names: &[String]) -> HashMap<u32, (u32, String)> {
    let mut out = HashMap::new();
    if wanted.is_empty() || names.is_empty() {
        return out;
    }
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in procs.flatten() {
        let pid = match entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        {
            Some(pid) => pid,
            None => continue,
        };
        let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else {
            continue;
        };
        let comm = raw.trim().to_ascii_lowercase();
        // The exe basename rescues the match when the process renamed itself
        // (a browser child almost always has). Unreadable (another user's
        // process) simply means comm is all we have.
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        let exe_name = exe
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str());
        if !process_is_excluded(&comm, exe_name, names) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Some(ino) = socket_inode(&fd.path()) {
                if wanted.contains(&ino) {
                    out.insert(ino, (pid, comm.clone()));
                }
            }
        }
        if out.len() >= wanted.len() {
            break;
        }
    }
    out
}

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
        if let Some(ino) = socket_inode(&entry.path()) {
            out.insert(ino);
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
        if decode_dump(&rx[..size], own, out)? {
            return Ok(());
        }
    }
}

/// Decode one received datagram of `SOCK_DIAG` replies into `out`.
///
/// Returns `true` when the kernel signalled end-of-dump (`NLMSG_DONE`), so the
/// caller stops reading. Split out of `dump_family` so the message-state
/// machine — multi-message buffers, `inode` filtering, the `TcpInfo` idle
/// pick, and `Done`/`Error` handling — is testable over canned bytes without
/// a host netlink socket (which is what `dump_sockets` needs).
fn decode_dump(buf: &[u8], own: &HashSet<u32>, out: &mut Vec<SocketObs>) -> std::io::Result<bool> {
    let mut off = 0;
    while off < buf.len() {
        let msg = <NetlinkMessage<SockDiagMessage>>::deserialize(&buf[off..])
            .map_err(|e| std::io::Error::other(format!("netlink decode: {e}")))?;
        match msg.payload {
            NetlinkPayload::InnerMessage(SockDiagMessage::InetResponse(r)) => {
                if !own.contains(&r.header.inode) {
                    let idle = r.nlas.iter().find_map(|n| match n {
                        Nla::TcpInfo(ti) => Some(ti.last_data_sent.min(ti.last_data_recv) as u64),
                        _ => None,
                    });
                    if let Some(idle_ms) = idle {
                        out.push(SocketObs {
                            peer: r.header.socket_id.destination_address,
                            peer_port: r.header.socket_id.destination_port,
                            idle_ms,
                            // Carried so the caller can attribute the
                            // socket to its owning process.
                            inode: r.header.inode,
                        });
                    }
                }
            }
            NetlinkPayload::Done(_) => return Ok(true),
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
    Ok(false)
}

/// Merge a fresh resolution into the previous peer table with a grace window.
///
/// `resolve_peers` skips a host whose lookup failed, so a blip on one of five
/// hosts would otherwise drop just that provider's IPs until the next cycle
/// and `active` would go silent for it. Entries last seen within
/// `STALE_GRACE` survive one missed resolution; anything older and currently
/// unresolved is forgotten, and `last_seen` is pruned to what remains.
fn merge_peers(
    previous: &[PeerEntry],
    fresh: Vec<PeerEntry>,
    last_seen: &mut std::collections::HashMap<PeerEntry, Instant>,
    now: Instant,
) -> Vec<PeerEntry> {
    let mut next: Vec<PeerEntry> = Vec::new();
    for e in fresh {
        last_seen.insert(e.clone(), now);
        if !next.contains(&e) {
            next.push(e);
        }
    }
    for e in previous {
        let seen = last_seen.get(e).copied().unwrap_or(now);
        if now.duration_since(seen) < STALE_GRACE && !next.contains(e) {
            next.push(e.clone());
        }
    }
    last_seen.retain(|e, _| next.contains(e));
    next
}

/// Owns the resolved peer table and refreshes it on a schedule.
pub struct Sampler {
    targets: Vec<(String, String, u16)>,
    peers: Vec<PeerEntry>,
    resolved_at: Option<Instant>,
    pub window_ms: u64,
    warned: bool,
    /// When each address in `peers` was last returned by a resolution, for the
    /// `STALE_GRACE` window (see `refresh_peers_if_due`).
    last_seen: std::collections::HashMap<PeerEntry, Instant>,
    /// Process names whose sockets never count as metered activity.
    excluded_procs: Vec<String>,
    /// Sockets dropped by the owner filter during the last sample, kept for
    /// `--doctor` so an apparently idle provider is explainable.
    last_excluded: Vec<ExcludedHit>,
}

impl Sampler {
    pub fn new(targets: Vec<(String, String, u16)>, window_ms: u64) -> Self {
        Self::with_excluded(
            targets,
            window_ms,
            DEFAULT_EXCLUDED_PROCESSES
                .iter()
                .map(|s| s.to_string())
                .collect(),
        )
    }

    /// `excluded_procs` replaces [`DEFAULT_EXCLUDED_PROCESSES`]; an empty list
    /// disables owner filtering entirely.
    pub fn with_excluded(
        targets: Vec<(String, String, u16)>,
        window_ms: u64,
        excluded_procs: Vec<String>,
    ) -> Self {
        Self {
            targets,
            peers: Vec::new(),
            resolved_at: None,
            last_seen: std::collections::HashMap::new(),
            window_ms,
            warned: false,
            excluded_procs,
            last_excluded: Vec::new(),
        }
    }

    fn refresh_peers_if_due(&mut self) {
        let due = match self.resolved_at {
            None => true,
            Some(t) => t.elapsed() >= RESOLVE_EVERY,
        };
        if !due {
            return;
        }
        let fresh = resolve_peers(&self.targets);
        let now = Instant::now();
        self.peers = merge_peers(&self.peers, fresh, &mut self.last_seen, now);
        self.resolved_at = Some(now);
    }

    fn warn_once(&mut self, e: &str) {
        if !self.warned {
            eprintln!("llmedomed: activity signal unavailable ({e}); continuing without it");
            self.warned = true;
        }
    }

    /// One sample: active provider ids ordered by most-recent activity, after
    /// dropping sockets owned by excluded processes. Records those drops in
    /// `last_excluded`. A failed socket dump yields nothing (no signal ≠
    /// crash) and warns once.
    fn sample(&mut self) -> Vec<String> {
        self.refresh_peers_if_due();
        let socks = match dump_sockets() {
            Ok(s) => s,
            Err(e) => {
                self.warn_once(&e.to_string());
                self.last_excluded.clear();
                return Vec::new();
            }
        };

        // Cheap gate first: if no socket even looks like provider traffic,
        // there is nothing to attribute and the /proc walk is skipped entirely
        // (the common case, sampled every couple of seconds).
        let cands = active::candidates(&self.peers, &socks, self.window_ms);
        if cands.is_empty() || self.excluded_procs.is_empty() {
            self.last_excluded.clear();
            return active::active_order(&self.peers, &socks, self.window_ms);
        }

        let wanted: HashSet<u32> = cands.iter().map(|(s, _)| s.inode).collect();
        let owners = excluded_owners(&wanted, &self.excluded_procs);
        if owners.is_empty() {
            self.last_excluded.clear();
            return active::active_order(&self.peers, &socks, self.window_ms);
        }

        self.last_excluded = cands
            .iter()
            .filter(|(s, _)| owners.contains_key(&s.inode))
            .map(|(s, id)| match owners.get(&s.inode) {
                Some((pid, comm)) => ExcludedHit {
                    provider: (*id).to_string(),
                    process: comm.clone(),
                    pid: *pid,
                    ip: s.peer,
                    port: s.peer_port,
                },
                None => ExcludedHit {
                    provider: (*id).to_string(),
                    process: String::new(),
                    pid: 0,
                    ip: s.peer,
                    port: s.peer_port,
                },
            })
            .collect();
        let kept: Vec<SocketObs> = socks
            .iter()
            .filter(|s| !owners.contains_key(&s.inode))
            .cloned()
            .collect();
        active::active_order(&self.peers, &kept, self.window_ms)
    }

    /// Provider ids with socket activity inside the window (de-duplicated,
    /// alphabetical).
    pub fn active_ids(&mut self) -> BTreeSet<String> {
        self.sample().into_iter().collect()
    }

    /// Same as `active_ids` but ordered by most-recent activity — the order
    /// the state file's `active` list uses, so `active[0]` is the provider
    /// actually in use right now.
    pub fn active_order(&mut self) -> Vec<String> {
        self.sample()
    }

    /// The sockets the owner filter dropped during the last sample.
    pub fn exclusions(&self) -> &[ExcludedHit] {
        &self.last_excluded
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

    fn peer(ip: &str, port: u16, id: &str) -> PeerEntry {
        PeerEntry {
            ip: ip.parse().unwrap(),
            port,
            id: id.to_string(),
        }
    }

    #[test]
    fn merge_keeps_unresolved_peers_within_the_grace_window() {
        let mut seen = std::collections::HashMap::new();
        let a = peer("1.1.1.1", 443, "anthropic");
        let b = peer("2.2.2.2", 443, "openai");
        let now = Instant::now();
        // First sighting records both.
        let table = merge_peers(&[], vec![a.clone(), b.clone()], &mut seen, now);
        assert_eq!(table, vec![a.clone(), b.clone()]);
        // A blip: `b`'s host failed to resolve, so `fresh` lists only `a`.
        // `b` stays — its last sighting is inside the grace window.
        let later = now + Duration::from_secs(301);
        let table = merge_peers(&table, vec![a.clone()], &mut seen, later);
        assert_eq!(table, vec![a.clone(), b.clone()]);
        // Past the grace window the stale address is forgotten, and its
        // `last_seen` entry is pruned rather than leaking.
        let much_later = now + STALE_GRACE + Duration::from_secs(1);
        let table = merge_peers(&table, vec![a.clone()], &mut seen, much_later);
        assert_eq!(table, vec![a]);
        assert!(seen.get(&b).is_none(), "stale entry must not leak");
    }

    #[test]
    fn merge_dedupes_a_repeated_fresh_entry() {
        let mut seen = std::collections::HashMap::new();
        let a = peer("1.1.1.1", 443, "anthropic");
        let now = Instant::now();
        let table = merge_peers(&[], vec![a.clone(), a.clone()], &mut seen, now);
        assert_eq!(table, vec![a]);
    }

    #[test]
    fn local_targets_are_dropped_without_dns() {
        let t = vec![
            ("x".to_string(), "localhost".to_string(), 8080u16),
            ("y".to_string(), "127.0.0.1".to_string(), 1234),
            ("z".to_string(), "192.168.1.9".to_string(), 11434),
        ];
        assert!(resolve_peers(&t).is_empty());
    }

    /// Opt-in: this probe touches the host's real netlink socket, so it is
    /// skipped unless `LLMEDOMED_TEST_NETLINK=1` (a restricted container or
    /// CI sandbox without `sock_diag` would otherwise fail the suite).
    fn netlink_probe_enabled() -> bool {
        matches!(
            std::env::var("LLMEDOMED_TEST_NETLINK")
                .ok()
                .as_deref()
                .unwrap_or(""),
            "1" | "true" | "yes" | "on"
        )
    }

    #[test]
    #[ignore = "requires host sock_diag; run with LLMEDOMED_TEST_NETLINK=1"]
    fn dump_sockets_runs_unprivileged() {
        // Must not error on a normal Linux user session; the result may be
        // empty on a box with no established TCP connections.
        assert!(netlink_probe_enabled());
        let r = dump_sockets();
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    #[ignore = "requires host sock_diag; run with LLMEDOMED_TEST_NETLINK=1"]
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

    fn default_names() -> Vec<String> {
        DEFAULT_EXCLUDED_PROCESSES
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    #[test]
    fn comm_matches_exact_case_and_truncation() {
        assert!(comm_matches("firefox", "firefox"));
        assert!(comm_matches("Firefox", "FIREFOX"));
        assert!(comm_matches("  chrome  ", "chrome"));
        // The kernel truncates comm to 15 bytes; a full-length comm is
        // accepted as a prefix of the configured name.
        assert!(comm_matches("chromium-browse", "chromium-browser"));
        assert!(comm_matches("QtWebEngineProc", "QtWebEngineProcess"));
        assert!(comm_matches("chrome_crashpad", "chrome_crashpad_handler"));
        // A shorter comm is never a prefix match: "chro" is not "chrome".
        assert!(!comm_matches("chro", "chrome"));
        assert!(!comm_matches("chrome", "chrome_crashpad_handler"));
        assert!(!comm_matches("python3", "firefox"));
        assert!(!comm_matches("", "firefox"));
        assert!(!comm_matches("firefox", ""));
    }

    #[test]
    fn default_exclusions_cover_browsers_but_not_harnesses() {
        for name in ["firefox", "chrome", "chromium", "Google-Chrome", "msedge"] {
            assert!(
                DEFAULT_EXCLUDED_PROCESSES
                    .iter()
                    .any(|d| comm_matches(name, d)),
                "{name} should be excluded by default"
            );
        }
        // Agent harnesses and interpreters must stay counted.
        for name in [
            "pi",
            "claude",
            "codex",
            "python3",
            "node",
            "curl",
            "llmedomed",
        ] {
            assert!(
                !DEFAULT_EXCLUDED_PROCESSES
                    .iter()
                    .any(|d| comm_matches(name, d)),
                "{name} must not be excluded"
            );
        }
    }

    #[test]
    fn socket_inode_only_accepts_socket_fds() {
        use std::os::unix::io::AsRawFd;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let path = format!("/proc/self/fd/{}", client.as_raw_fd());
        let ino = socket_inode(std::path::Path::new(&path));
        assert!(matches!(ino, Some(n) if n > 0), "socket fd had no inode");
        // A non-socket fd and a missing path are both `None`.
        let devnull = std::fs::File::open("/dev/null").unwrap();
        let path = format!("/proc/self/fd/{}", devnull.as_raw_fd());
        assert_eq!(socket_inode(std::path::Path::new(&path)), None);
        assert_eq!(
            socket_inode(std::path::Path::new("/proc/self/fd/999999")),
            None
        );
    }

    #[test]
    fn excluded_owners_attributes_the_matching_process() {
        use std::os::unix::io::AsRawFd;
        // Point the walker at one of *this* process's socket inodes, under a
        // name that matches us: it must find us, which proves the inode →
        // (pid, comm) attribution works end to end.
        //
        // The inode is taken from a socket this test keeps alive rather than
        // plucked from `own_socket_inodes()`: other tests in this binary open
        // and close sockets concurrently, and an inode picked that way can be
        // gone before the walk reaches it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_accepted, _) = listener.accept().unwrap();
        let fd_path = format!("/proc/self/fd/{}", client.as_raw_fd());
        let ino = socket_inode(std::path::Path::new(&fd_path)).expect("client fd is a socket");
        // /proc/<pid>/comm, not /proc/self/comm: the latter reports the
        // *current thread*, which the test harness renames to the test path.
        // The walker reads the main thread's comm, so the test must too.
        let comm = std::fs::read_to_string(format!("/proc/{}/comm", std::process::id()))
            .unwrap()
            .trim()
            .to_ascii_lowercase();
        let mut wanted = HashSet::new();
        wanted.insert(ino);
        let got = excluded_owners(&wanted, std::slice::from_ref(&comm));
        assert_eq!(
            got.get(&ino).map(|(pid, c)| (*pid, c.clone())),
            Some((std::process::id(), comm))
        );
    }

    #[test]
    fn renamed_browser_children_are_matched_by_their_exe() {
        // Firefox's content processes: comm renamed to a 15-byte truncation of
        // "Isolated Web Content", exe still the browser binary.
        assert!(process_is_excluded(
            "Isolated Web Co",
            Some("firefox"),
            &default_names()
        ));
        assert!(process_is_excluded(
            "Web Content",
            Some("WebKitWebProcess"),
            &default_names()
        ));
        // A renamed *helper* whose binary lives elsewhere is not a browser.
        assert!(!process_is_excluded(
            "forkserver",
            Some("python3"),
            &default_names()
        ));
        // A harness is never rescued by an exe that merely looks browser-ish.
        assert!(!process_is_excluded("pi", Some("curl"), &default_names()));
        // Exact-only exe match: no prefix games on the exe side.
        assert!(!process_is_excluded(
            "x",
            Some("chromium-brows"),
            &default_names()
        ));
        assert!(process_is_excluded(
            "x",
            Some("chromium-browser"),
            &default_names()
        ));
        assert!(process_is_excluded("x", Some("FIREFOX"), &default_names()));
        assert!(!process_is_excluded("x", None, &default_names()));
    }

    #[test]
    fn excluded_owners_short_circuits_and_skips_unmatched() {
        let names: Vec<String> = vec!["firefox".into(), "chrome".into()];
        assert!(excluded_owners(&HashSet::new(), &names).is_empty());
        let mut wanted = HashSet::new();
        wanted.insert(u32::MAX);
        // An inode nobody holds, and a list of names no process has.
        assert!(excluded_owners(&wanted, &names).is_empty());
        assert!(excluded_owners(&wanted, &Vec::new()).is_empty());
    }
}
