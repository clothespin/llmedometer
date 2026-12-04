//! "Active" detection: which providers are being used *right now*.
//!
//! The signal is the transport layer, not any particular agent harness. Every
//! request to a metered provider is a TCP connection from this machine to that
//! provider's endpoint, and the kernel reports, per socket, how long ago data
//! last moved (`TCP_INFO.tcpi_last_data_sent` / `tcpi_last_data_recv`). A
//! provider is "active" when at least one socket to one of its resolved
//! endpoints has moved data within the window. This works for any harness —
//! Hermes, Claude Code, Codex, a `curl` loop in bash — with no cooperation
//! from it and no extra provider API calls.
//!
//! This module is the **pure** half: URL → host/port, "is this a local
//! endpoint?" (local and LAN endpoints never count as metered activity), and
//! the join between resolved peers and observed sockets. It does no I/O. The
//! host-specific half (DNS resolution, the netlink `sock_diag` dump, excluding
//! our own sockets, and dropping sockets owned by browser/UI processes) lives
//! in the `llmedomed` binary.
//!
//! The join is deliberately IP-and-port only: a TCP peer carries no hostname,
//! so a CDN edge shared between providers is the one irreducible ambiguity
//! (`platform.deepseek.com` and `api.deepseek.com` are the same CloudFront IP,
//! and any CloudFront customer can land on it). The host half resolves most
//! of that ambiguity by *owner* rather than name — see
//! `ExcludedHit` and `DEFAULT_EXCLUDED_PROCESSES` in `llmedomed`'s `activity`
//! module.
//!
//! Remaining blind spots, by design: traffic via an HTTP proxy or userspace
//! VPN shows the proxy as the peer; a harness in another network namespace
//! (container) is invisible; a CDN edge shared with an unrelated site owned by
//! a *non*-browser process can still produce a false positive. None of these
//! is worse than not having a signal.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// A resolved provider endpoint: sockets whose peer is `ip:port` count as
/// activity for provider `id`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerEntry {
    pub ip: IpAddr,
    pub port: u16,
    pub id: String,
}

/// One observed TCP socket: its peer, how long ago data last moved on it
/// (the smaller of last-sent / last-received, in milliseconds), and the
/// kernel socket inode.
///
/// `inode` is opaque to this module — it is never used by the join. The
/// host-specific half maps inode → owning process (`/proc/*/fd`) to drop
/// browser/UI sockets, which needs the socket to carry its identity out of
/// the `sock_diag` dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketObs {
    pub peer: IpAddr,
    pub peer_port: u16,
    pub idle_ms: u64,
    pub inode: u32,
}

/// Extract `(host, port)` from an `http(s)://` URL without a URL crate. The
/// port defaults by scheme (`https` → 443, `http` → 80). IPv6 literals in
/// brackets are supported. Returns `None` for anything that is not an
/// absolute http(s) URL with a non-empty host.
pub fn host_port_of(url: &str) -> Option<(String, u16)> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        // [v6]:port or [v6]
        let (h, after) = rest.split_once(']')?;
        let p = match after.strip_prefix(':') {
            Some(p) if !p.is_empty() => p.parse().ok()?,
            Some(_) => return None,
            None => default_port,
        };
        (h.to_string(), p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if p.is_empty() {
            return None;
        }
        (h.to_string(), p.parse().ok()?)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

/// Collapse an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) to its IPv4 form so
/// a dual-stack socket dump matches a v4 resolution.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => ip,
        },
        v4 => v4,
    }
}

/// `true` for addresses that can never be a metered provider: loopback,
/// unspecified, RFC 1918 private, link-local, CGNAT (100.64/10), IPv6 ULA
/// (fc00::/7) and IPv6 link-local. A `base_url` pointing at a local proxy or a
/// LAN inference box resolves here and is dropped from the peer table.
pub fn is_local_ip(ip: &IpAddr) -> bool {
    match normalize_ip(*ip) {
        IpAddr::V4(v4) => is_local_v4(&v4),
        IpAddr::V6(v6) => is_local_v6(&v6),
    }
}

fn is_local_v4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 (CGNAT)
}

fn is_local_v6(ip: &Ipv6Addr) -> bool {
    let s = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link local
}

/// `true` when a hostname is obviously local without resolving it.
pub fn is_local_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local") || h.ends_with(".lan")
    {
        return true;
    }
    match h.parse::<IpAddr>() {
        Ok(ip) => is_local_ip(&ip),
        Err(_) => false,
    }
}

/// A socket whose traffic *would* have counted as activity for `provider`
/// but was dropped because the process owning it is not a metered API client
/// (a browser, a webview). Emitted by the host half so `--doctor` can explain
/// a provider that looks idle despite a live socket to its endpoint — the
/// usual reason being a web-console tab on the same CDN edge as the API host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedHit {
    pub provider: String,
    /// `comm` of the owning process, as the kernel reports it.
    pub process: String,
    pub pid: u32,
    pub ip: IpAddr,
    pub port: u16,
}

/// Sockets inside the window whose peer matches *some* provider, each paired
/// with the provider id it would be attributed to. Pure — no I/O.
///
/// This is the cheap pre-filter the host half runs before attributing sockets
/// to processes: when it returns nothing there is no candidate activity, so
/// no `/proc` walk is needed at all. A socket on an IP shared by two providers
/// (a CDN edge) appears once per provider, which is what lets the sampler
/// explain *which* attribution it dropped.
pub fn candidates<'a>(
    peers: &'a [PeerEntry],
    sockets: &'a [SocketObs],
    window_ms: u64,
) -> Vec<(&'a SocketObs, &'a str)> {
    let mut out = Vec::new();
    for s in sockets {
        if s.idle_ms > window_ms {
            continue;
        }
        let peer = normalize_ip(s.peer);
        for p in peers {
            if p.port == s.peer_port && normalize_ip(p.ip) == peer {
                out.push((s, p.id.as_str()));
            }
        }
    }
    out
}

/// Which provider ids are active: some socket to one of the provider's peers
/// moved data within `window_ms`. Pure — no I/O. Sorted and de-duplicated.
pub fn active_ids(peers: &[PeerEntry], sockets: &[SocketObs], window_ms: u64) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for s in sockets {
        if s.idle_ms > window_ms {
            continue;
        }
        let peer = normalize_ip(s.peer);
        for p in peers {
            if p.port == s.peer_port && normalize_ip(p.ip) == peer {
                out.insert(p.id.clone());
            }
        }
    }
    out
}

/// Active provider ids ordered by most-recent socket activity (lowest idle
/// time first; alphabetical tie-break for stability). This — not
/// alphabetical — order is what the state file's `active` list exposes, so
/// readers' `active[0]` lands on the provider actually in use right now
/// rather than the alphabetically-first active one.
pub fn active_order(peers: &[PeerEntry], sockets: &[SocketObs], window_ms: u64) -> Vec<String> {
    use std::collections::HashMap;
    let mut best: HashMap<String, u64> = HashMap::new();
    for s in sockets {
        if s.idle_ms > window_ms {
            continue;
        }
        let peer = normalize_ip(s.peer);
        for p in peers {
            if p.port == s.peer_port && normalize_ip(p.ip) == peer {
                match best.get_mut(&p.id) {
                    Some(prev) => {
                        *prev = (*prev).min(s.idle_ms);
                    }
                    None => {
                        best.insert(p.id.clone(), s.idle_ms);
                    }
                }
            }
        }
    }
    let mut out: Vec<(String, u64)> = best.into_iter().collect();
    out.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    out.into_iter().map(|(id, _)| id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn host_port_parses_common_shapes() {
        assert_eq!(
            host_port_of("https://api.anthropic.com"),
            Some(("api.anthropic.com".into(), 443))
        );
        assert_eq!(
            host_port_of("https://api.anthropic.com/"),
            Some(("api.anthropic.com".into(), 443))
        );
        assert_eq!(
            host_port_of("http://Chatgpt.com/backend-api/x?y=1"),
            Some(("chatgpt.com".into(), 80))
        );
        assert_eq!(
            host_port_of("https://openrouter.ai:8443/api/v1"),
            Some(("openrouter.ai".into(), 8443))
        );
        assert_eq!(
            host_port_of("http://user:pw@host.example:81/"),
            Some(("host.example".into(), 81))
        );
        assert_eq!(
            host_port_of("http://[::1]:8080/v1"),
            Some(("::1".into(), 8080))
        );
        assert_eq!(
            host_port_of("http://[2001:db8::1]/v1"),
            Some(("2001:db8::1".into(), 80))
        );
    }

    #[test]
    fn host_port_rejects_junk() {
        assert_eq!(host_port_of("api.anthropic.com"), None);
        assert_eq!(host_port_of("ftp://x"), None);
        assert_eq!(host_port_of("https://"), None);
        assert_eq!(host_port_of("https://host:"), None);
        assert_eq!(host_port_of("https://host:notaport/"), None);
    }

    #[test]
    fn local_ips_are_local() {
        for s in [
            "127.0.0.1",
            "127.8.8.8",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.9",
            "172.31.255.1",
            "192.168.1.5",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:192.168.0.1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_local_ip(&ip(s)), "{s} should be local");
        }
    }

    #[test]
    fn public_ips_are_not_local() {
        for s in [
            "160.79.104.10",
            "172.32.0.1",
            "100.128.0.1",
            "8.8.8.8",
            "2606:4700::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_local_ip(&ip(s)), "{s} should be public");
        }
    }

    #[test]
    fn local_hosts_by_name() {
        assert!(is_local_host("localhost"));
        assert!(is_local_host("LOCALHOST."));
        assert!(is_local_host("box.local"));
        assert!(is_local_host("nas.lan"));
        assert!(is_local_host("127.0.0.1"));
        assert!(is_local_host("[fd00::1]".trim_matches(['[', ']'])));
        assert!(!is_local_host("api.anthropic.com"));
        assert!(!is_local_host("160.79.104.10"));
    }

    fn peers() -> Vec<PeerEntry> {
        vec![
            PeerEntry {
                ip: ip("160.79.104.10"),
                port: 443,
                id: "anthropic".into(),
            },
            PeerEntry {
                ip: ip("104.18.32.47"),
                port: 443,
                id: "openrouter".into(),
            },
            PeerEntry {
                ip: ip("2606:4700::1"),
                port: 443,
                id: "openrouter".into(),
            },
        ]
    }

    fn obs(peer: &str, port: u16, idle_ms: u64) -> SocketObs {
        SocketObs {
            peer: ip(peer),
            peer_port: port,
            idle_ms,
            inode: 0,
        }
    }

    fn obs_inode(peer: &str, port: u16, idle_ms: u64, inode: u32) -> SocketObs {
        SocketObs {
            peer: ip(peer),
            peer_port: port,
            idle_ms,
            inode,
        }
    }

    #[test]
    fn candidates_lists_in_window_provider_sockets_with_id() {
        let socks = vec![
            obs_inode("160.79.104.10", 443, 500, 11), // anthropic, fresh
            obs_inode("104.18.32.47", 443, 90_000, 12), // stale → not a candidate
            obs_inode("8.8.8.8", 443, 1, 13),         // not a provider peer
        ];
        let p = peers();
        let c = candidates(&p, &socks, 30_000);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].1, "anthropic");
        assert_eq!(c[0].0.inode, 11);
    }

    #[test]
    fn candidates_lists_shared_ip_once_per_provider() {
        // One CDN edge claimed by two providers: the same socket is a
        // candidate for both, so a drop can be attributed to each.
        let mut peers = peers();
        peers.push(PeerEntry {
            ip: ip("104.18.32.47"),
            port: 443,
            id: "deepseek".into(),
        });
        let socks = vec![obs_inode("104.18.32.47", 443, 10, 7)];
        let mut ids: Vec<&str> = candidates(&peers, &socks, 30_000)
            .iter()
            .map(|(_, id)| *id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["deepseek", "openrouter"]);
    }

    #[test]
    fn candidates_empty_when_nothing_matches() {
        let socks = vec![obs_inode("8.8.8.8", 443, 0, 3)];
        assert!(candidates(&peers(), &socks, 30_000).is_empty());
    }

    #[test]
    fn active_within_window_only() {
        let socks = vec![
            obs("160.79.104.10", 443, 4_500), // fresh → anthropic
            obs("104.18.32.47", 443, 90_000), // stale
            obs("8.8.8.8", 443, 1),           // not a provider
        ];
        let a = active_ids(&peers(), &socks, 30_000);
        assert_eq!(a.iter().cloned().collect::<Vec<_>>(), vec!["anthropic"]);
    }

    #[test]
    fn port_must_match() {
        let socks = vec![obs("160.79.104.10", 8443, 1)];
        assert!(active_ids(&peers(), &socks, 30_000).is_empty());
    }

    #[test]
    fn v4_mapped_v6_matches_v4_peer() {
        let socks = vec![obs("::ffff:160.79.104.10", 443, 10)];
        let a = active_ids(&peers(), &socks, 30_000);
        assert!(a.contains("anthropic"));
    }

    #[test]
    fn de_dups_and_sorts() {
        let socks = vec![
            obs("2606:4700::1", 443, 1),
            obs("104.18.32.47", 443, 2),
            obs("160.79.104.10", 443, 3),
        ];
        let a = active_ids(&peers(), &socks, 30_000);
        assert_eq!(
            a.iter().cloned().collect::<Vec<_>>(),
            vec!["anthropic", "openrouter"]
        );
    }

    #[test]
    fn boundary_is_inclusive() {
        let socks = vec![obs("160.79.104.10", 443, 30_000)];
        assert!(!active_ids(&peers(), &socks, 30_000).is_empty());
        let socks = vec![obs("160.79.104.10", 443, 30_001)];
        assert!(active_ids(&peers(), &socks, 30_000).is_empty());
    }

    #[test]
    fn order_most_recent_first_not_alphabetical() {
        // anthropic is more recent, openrouter is stale-but-in-window.
        let socks = vec![
            obs("160.79.104.10", 443, 500),
            obs("104.18.32.47", 443, 4_000),
        ];
        assert_eq!(
            active_order(&peers(), &socks, 30_000),
            vec!["anthropic", "openrouter"]
        );
    }

    #[test]
    fn order_reverse_of_alphabetical_when_fresher() {
        // openrouter is the freshest even though it sorts after anthropic.
        let socks = vec![
            obs("160.79.104.10", 443, 4_000),
            obs("104.18.32.47", 443, 500),
        ];
        assert_eq!(
            active_order(&peers(), &socks, 30_000),
            vec!["openrouter", "anthropic"]
        );
    }

    #[test]
    fn order_multiple_sockets_use_minimum_idle() {
        // openrouter has two sockets (v4 + v6); its freshest beats anthropic.
        let socks = vec![
            obs("104.18.32.47", 443, 9_000),
            obs("2606:4700::1", 443, 300),
            obs("160.79.104.10", 443, 5_000),
        ];
        assert_eq!(
            active_order(&peers(), &socks, 30_000),
            vec!["openrouter", "anthropic"]
        );
    }

    #[test]
    fn order_excludes_stale_and_dedups() {
        // openrouter v6 is stale; only v4 in-window. anthropic freshest.
        let socks = vec![
            obs("2606:4700::1", 443, 60_000),
            obs("104.18.32.47", 443, 8_000),
            obs("104.18.32.47", 443, 9_000),
            obs("160.79.104.10", 443, 1_000),
        ];
        assert_eq!(
            active_order(&peers(), &socks, 30_000),
            vec!["anthropic", "openrouter"]
        );
    }

    #[test]
    fn order_equal_idle_breaks_alphabetically() {
        let socks = vec![
            obs("104.18.32.47", 443, 1_000),
            obs("160.79.104.10", 443, 1_000),
        ];
        assert_eq!(
            active_order(&peers(), &socks, 30_000),
            vec!["anthropic", "openrouter"]
        );
    }
}
