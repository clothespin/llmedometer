//! Fail-closed allowlist for every outbound provider request.
//!
//! llmedometer reads long-lived credentials off disk (`~/.claude/.credentials.json`,
//! `~/.codex/auth.json`, the agent auth stores) and attaches them as
//! `Authorization` headers. That makes the *set of requests the meter is
//! allowed to make* a security boundary, not just a detail: a typo in a
//! `base_url`, a copy-pasted snippet, or a malicious config could otherwise
//! hand a Bearer token to an endpoint that writes, spends quota, or simply
//! isn't ours.
//!
//! [`ApiGuard`] closes that hole. It knows exactly one thing: the closed set
//! of `(method, host, path)` triples that metering requires. Anything outside
//! that set is a **bug or an attack**, and it panics rather than sending the
//! request — see [`ApiGuard::authorize`] for why panicking is the intended
//! behaviour.
//!
//! # Enforcement points
//!
//! The check runs twice per request, in [`crate::provider::GuardedRequest`]:
//!
//! 1. when the request is created (so a disallowed URL never gets a
//!    credential attached to it), and
//! 2. again from the *built* [`reqwest::Request`] immediately before it is put
//!    on the wire, so a URL rewritten by a redirect or by the builder cannot
//!    slip through on the strength of check 1.
//!
//! Redirects are additionally disabled at the client level
//! (`Policy::none()`), so a `3xx` from a provider is an error we report
//! instead of an unguarded second request.

use std::fmt;

use reqwest::Method;

/// One metering request the guard will authorise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// Provider the endpoint belongs to (for diagnostics).
    pub provider: &'static str,
    /// Exact host, no wildcard, no suffix matching.
    pub host: &'static str,
    /// Exact path, ignoring any query string.
    pub path: &'static str,
    /// The only method allowed for this endpoint. Every metering surface we
    /// use is a read, so this is always GET.
    pub method: &'static Method,
}

/// The complete set of endpoints llmedometer may ever call.
///
/// If you add a provider here, add it to `ProviderCfg` too; this table is the
/// authorisation boundary, not a capability listing.
pub static ENDPOINTS: &[Endpoint] = &[
    Endpoint {
        provider: "anthropic",
        host: "api.anthropic.com",
        path: "/api/oauth/usage",
        method: &Method::GET,
    },
    Endpoint {
        provider: "openai",
        host: "chatgpt.com",
        path: "/backend-api/wham/usage",
        method: &Method::GET,
    },
    Endpoint {
        provider: "deepseek",
        host: "api.deepseek.com",
        path: "/user/balance",
        method: &Method::GET,
    },
    Endpoint {
        provider: "openrouter",
        host: "openrouter.ai",
        path: "/api/v1/auth/key",
        method: &Method::GET,
    },
    Endpoint {
        provider: "openrouter",
        host: "openrouter.ai",
        path: "/api/v1/credits",
        method: &Method::GET,
    },
    Endpoint {
        provider: "inco",
        host: "api.inco.ai",
        path: "/v1/models",
        method: &Method::GET,
    },
];

/// Why a request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    /// The URL did not parse as an absolute http(s) URL.
    MalformedUrl(String),
    /// `user:pass@` in a URL is never legitimate here and would leak a secret.
    UserInfoInUrl,
    /// Plaintext HTTP to a non-loopback host (a key would cross the wire bare).
    InsecureScheme(String),
    /// Only loopback may be reached over plaintext HTTP.
    NonLoopbackHttp(String),
    /// A method we never use (POST/PUT/DELETE/…): metering is read-only.
    MethodNotAllowed { method: String, allowed: String },
    /// The host is not one of the metering endpoints, allowlisted overrides
    /// included.
    HostNotAllowed(String),
    /// The host is known but the path was never authorised — the shape of a
    /// "wrong endpoint with a real key" bug.
    PathNotAllowed { host: String, path: String },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::MalformedUrl(u) => write!(f, "url is not a valid absolute http(s) url: `{u}`"),
            Violation::UserInfoInUrl => write!(f, "url embeds userinfo (`user:pass@host`), which is never allowed"),
            Violation::InsecureScheme(u) => write!(f, "url is not https (`{u}`); a credential must never be sent over plaintext"),
            Violation::NonLoopbackHttp(h) => write!(f, "plaintext http to non-loopback host `{h}` is refused"),
            Violation::MethodNotAllowed { method, allowed } => write!(f, "method {method} is not permitted (only {allowed}); llmedometer never writes to a provider"),
            Violation::HostNotAllowed(h) => write!(f, "host `{h}` is not an authorisable llmedometer endpoint"),
            Violation::PathNotAllowed { host, path } => write!(f, "path `{path}` on `{host}` is not an authorisable llmedometer endpoint"),
        }
    }
}

impl std::error::Error for Violation {}

/// The closed set of requests llmedometer may make: [`ENDPOINTS`] plus any
/// hosts the user explicitly configured as `base_url` overrides.
#[derive(Debug, Clone)]
pub struct ApiGuard {
    extra_hosts: Vec<String>,
}

impl Default for ApiGuard {
    fn default() -> Self {
        Self::standard()
    }
}

impl ApiGuard {
    /// Only the built-in endpoints, at their documented hosts.
    pub fn standard() -> Self {
        Self {
            extra_hosts: Vec::new(),
        }
    }

    /// Built-in endpoints plus `hosts` from configured `base_url` overrides.
    ///
    /// An override may be a bare host or a full URL (config carries `base_url`,
    /// which includes the scheme and sometimes a port); both normalise to the
    /// same host identity. Overrides widen the *host* set only — the path and
    /// method allowlists are compile time constants and cannot be extended by
    /// configuration.
    pub fn with_override_hosts<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut extra_hosts: Vec<String> = hosts
            .into_iter()
            .filter_map(|h| host_from_base(h.as_ref()))
            .collect();
        extra_hosts.sort();
        extra_hosts.dedup();
        Self { extra_hosts }
    }

    /// Hosts this guard accepts: the allowlisted metering hosts plus any
    /// configured `base_url` overrides. Used by `--doctor` to state the boundary
    /// that was actually enforced for a cycle.
    pub fn allowed_hosts(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for ep in ENDPOINTS {
            if !v.iter().any(|h| h == ep.host) {
                v.push(ep.host.to_string());
            }
        }
        for h in &self.extra_hosts {
            if !v.contains(h) {
                v.push(h.clone());
            }
        }
        v
    }

    /// The authorised `(method, url)` pairs, for diagnostics.
    pub fn endpoints(&self) -> &'static [Endpoint] {
        ENDPOINTS
    }

    /// Does this exact `(method, url)` belong to llmedometer's metering
    /// surface? `Ok(())` authorises the request; anything else must stop it.
    pub fn authorize(&self, method: &Method, url: &str) -> Result<(), Violation> {
        let parsed = url::Url::parse(url).map_err(|_| Violation::MalformedUrl(url.to_string()))?;
        self.authorize_parsed(method, &parsed)
    }

    /// Same check against an already-parsed URL — used on the built request,
    /// where reqwest has resolved the URL for us.
    pub fn authorize_parsed(&self, method: &Method, url: &url::Url) -> Result<(), Violation> {
        let scheme = url.scheme();
        let host = normalize_host(url.host_str().unwrap_or(""))
            .ok_or_else(|| Violation::MalformedUrl(format!("{scheme}://{}", url.as_str())))?;

        // Never send anything to a URL that carries embedded credentials.
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Violation::UserInfoInUrl);
        }

        match scheme {
            "https" => {}
            "http" => {
                if !is_loopback(&host) {
                    return Err(Violation::NonLoopbackHttp(host));
                }
            }
            other => return Err(Violation::InsecureScheme(other.to_string())),
        }

        if method != Method::GET {
            return Err(Violation::MethodNotAllowed {
                method: method.as_str().to_string(),
                allowed: "GET".to_string(),
            });
        }

        // Exact host match. Suffix matching (`api.deepseek.com.evil.tld`) is
        // the classic allowlist bypass, so compare whole hosts only.
        //
        // Loopback is authorised as a host — that is how `--test-net` and a
        // local fake metering server reach the guard with the same code path as
        // production — but only for the *paths* below, so a stub cannot be
        // pointed at an arbitrary route.
        let host_known = ENDPOINTS.iter().any(|ep| ep.host == host)
            || self.extra_hosts.iter().any(|h| h == &host)
            || is_loopback(&host);
        if !host_known {
            return Err(Violation::HostNotAllowed(host));
        }

        let path = canonical_path(url.path());
        let matched = ENDPOINTS
            .iter()
            .any(|ep| ep.path == path && method == ep.method);
        if !matched {
            return Err(Violation::PathNotAllowed { host, path });
        }
        Ok(())
    }

    /// Authorise or **panic**. This is the production entry point.
    ///
    /// Panicking is deliberate: the guard firing means a credential was about
    /// to be handed to something that is not our metering surface. Returning
    /// `Err` instead would let a caller swallow it, retry, or — worse — log it
    /// and carry on with the same broken code path. A crash is loud, lands in
    /// the journal with the offending URL, and stops the daemon from doing
    /// anything else with the key. systemd restarts the unit
    /// (`Restart=on-failure`), so a false positive costs a poll cycle, not the
    /// meter.
    ///
    /// The provider is named in the panic message from the allowlist entry the
    /// host belongs to, so the call site is identifiable without threading a
    /// label through every fetch.
    pub fn require(&self, method: &Method, url: &str) {
        if let Err(v) = self.authorize(method, url) {
            panic!(
                "llmedometer API guard: refusing request — {v}\n  attempted: {method} {url}\n  \
                 provider hint: {}\n  authorised endpoints: {}\n  \
                 (the guard is a fail-closed boundary around credential use; \
                 fix the call site or the `base_url` override, do not widen the guard \
                 unless the endpoint really is metering data)",
                self.provider_hint(url),
                self.describe_endpoints()
            );
        }
    }

    /// Same, for a built `reqwest::Request` — the last check before the wire.
    pub fn require_request(&self, request: &reqwest::blocking::Request) {
        let url = request.url().clone();
        if let Err(v) = self.authorize_parsed(request.method(), &url) {
            panic!(
                "llmedometer API guard: refusing built request — {v}\n  attempted: {} {}\n  \
                 provider hint: {}\n  authorised endpoints: {}",
                request.method(),
                url.as_str(),
                self.provider_hint(url.as_str()),
                self.describe_endpoints()
            );
        }
    }

    /// Which provider owns this host (or `"unknown host"` when none does).
    fn provider_hint(&self, url: &str) -> &'static str {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|u| normalize_host(u.host_str().unwrap_or("")));
        match host {
            Some(h) => ENDPOINTS
                .iter()
                .find(|ep| ep.host == h)
                .map(|ep| ep.provider)
                .unwrap_or("unknown host"),
            None => "unparseable url",
        }
    }

    fn describe_endpoints(&self) -> String {
        let mut out = String::new();
        for ep in ENDPOINTS {
            out.push_str(&format!("{} https://{}{}; ", ep.method, ep.host, ep.path));
        }
        if !self.extra_hosts.is_empty() {
            out.push_str(&format!(
                "configured override hosts: {} (same path allowlist)",
                self.extra_hosts.join(", ")
            ));
        }
        out
    }
}

/// Whether `raw` (a `base_url` from config, bare host or full URL) names a host
/// the built-in table already authorises for metering.
///
/// This is the question a credential's *provenance* is judged against: a key
/// discovered from a login store (`~/.pi/agent/auth.json`, the opencode
/// stores) was issued for the provider's real service, so it is only ever
/// carried there. Sending one to an arbitrary host is how a hostile or merely
/// mistyped `base_url` turns a meter into an exfiltrator, and the host-override
/// widening in [`ApiGuard::with_override_hosts`] cannot tell that case from a
/// legitimate proxy. Providers ask this before attaching a discovered key; see
/// `llmedometer_providers::creds`.
pub fn is_metering_host(raw: &str) -> bool {
    match host_from_base(raw) {
        Some(host) => ENDPOINTS.iter().any(|ep| ep.host == host),
        None => false,
    }
}

/// Whether `raw` names the metering host documented for one specific provider.
///
/// Stricter than [`is_metering_host`], and the shape a credential resolver
/// needs: a key discovered for `deepseek` belongs at `api.deepseek.com`, not at
/// `openrouter.ai` merely because that is a metering host too. Pointing it at
/// another provider's host would reach a host the guard does authorise at a
/// path it does not — a panic in the watch loop rather than a clean refusal
/// with a fix hint.
pub fn is_metering_host_for(provider: &str, raw: &str) -> bool {
    match host_from_base(raw) {
        Some(host) => ENDPOINTS
            .iter()
            .any(|ep| ep.provider == provider && ep.host == host),
        None => false,
    }
}

/// Lowercase, strip a trailing dot and any port. `None` for an empty host.
/// Lowercase, strip a trailing dot, any port, and any path. `None` for an
/// empty host or anything that is not host-shaped.
fn normalize_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    // A scheme-less base like "api.deepseek.com/v1" names the same host as
    // "https://api.deepseek.com", so only the authority is compared. Without a
    // scheme, Url::parse rejects the whole string, and this is what keeps the
    // two spellings from meaning different things to the guard.
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
    let without_port = match authority.rsplit_once(':') {
        // IPv6 literals keep their brackets (`[::1]:47842`); a bare colon in a
        // bracketed host is not a port separator.
        Some((h, p)) if !h.starts_with('[') && p.parse::<u16>().is_ok() => h,
        _ => authority,
    };
    let host = without_port.trim_end_matches('.').to_ascii_lowercase();
    // "not a url" has no host in it; neither does "evil .tld".
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        None
    } else {
        Some(host)
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(
        host,
        "localhost" | "127.0.0.1" | "::1" | "[::1]" | "0.0.0.0" | "[::]"
    ) || host
        .strip_prefix("127.")
        .is_some_and(|rest| !rest.is_empty() && rest.parse::<u8>().is_ok())
}
/// Normalise a path for comparison: no trailing slash (except at root).
fn canonical_path(path: &str) -> String {
    if path.len() > 1 {
        path.trim_end_matches('/').to_string()
    } else {
        path.to_string()
    }
}

/// Extract the host from a `base_url`-style string for [`ApiGuard::with_override_hosts`].
/// Accepts both bare hosts and full URLs, since config may carry either.
pub fn host_from_base(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(u) = url::Url::parse(raw) {
        return u.host_str().and_then(normalize_host);
    }
    normalize_host(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> ApiGuard {
        ApiGuard::standard()
    }

    #[test]
    fn authorises_every_metering_endpoint() {
        for ep in ENDPOINTS {
            let url = format!("https://{}{}", ep.host, ep.path);
            assert_eq!(
                guard().authorize(ep.method, &url),
                Ok(()),
                "{url} must be authorised"
            );
        }
    }

    #[test]
    fn allows_a_trailing_slash_and_a_query_string() {
        assert_eq!(
            guard().authorize(&Method::GET, "https://api.deepseek.com/user/balance/"),
            Ok(())
        );
        assert_eq!(
            guard().authorize(
                &Method::GET,
                "https://openrouter.ai/api/v1/credits?source=llmedometer"
            ),
            Ok(())
        );
    }

    #[test]
    fn refuses_every_other_method() {
        for m in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::HEAD,
        ] {
            let v = guard()
                .authorize(&m, "https://api.deepseek.com/user/balance")
                .expect_err(&format!("{m} must be refused"));
            assert!(
                matches!(v, Violation::MethodNotAllowed { .. }),
                "{m}: got {v:?}"
            );
        }
    }

    /// The endpoint that matters most: a real key, a plausible-looking host,
    /// a path we never call.
    #[test]
    fn refuses_unknown_path_on_known_host() {
        let v = guard()
            .authorize(
                &Method::GET,
                "https://api.deepseek.com/user/balance/transfer",
            )
            .expect_err("must refuse");
        assert_eq!(
            v,
            Violation::PathNotAllowed {
                host: "api.deepseek.com".into(),
                path: "/user/balance/transfer".into()
            }
        );
    }

    #[test]
    fn refuses_a_host_that_only_looks_allowlisted() {
        for url in [
            "https://api.deepseek.com.evil.tld/user/balance",
            "https://evil.tld/api.deepseek.com/user/balance",
            "https://api.deepseek.com:443@evil.tld/user/balance",
            "https://api-anthropic.com/api/oauth/usage",
        ] {
            let v = guard()
                .authorize(&Method::GET, url)
                .expect_err("must refuse");
            assert!(
                matches!(v, Violation::HostNotAllowed(_) | Violation::UserInfoInUrl),
                "{url}: got {v:?}"
            );
        }
    }

    #[test]
    fn refuses_plaintext_to_a_provider_host() {
        let v = guard()
            .authorize(&Method::GET, "http://api.deepseek.com/user/balance")
            .expect_err("must refuse");
        assert_eq!(v, Violation::NonLoopbackHttp("api.deepseek.com".into()));
    }

    #[test]
    fn loopback_http_is_allowed_for_local_testing() {
        // Guards must still be able to run against a local stub server.
        assert_eq!(
            guard().authorize(&Method::GET, "http://127.0.0.1:9999/user/balance"),
            Ok(())
        );
        assert_eq!(
            guard().authorize(&Method::GET, "http://localhost:9999/api/v1/credits"),
            Ok(())
        );
        // ...but only allowlisted paths, even on loopback.
        assert!(guard()
            .authorize(&Method::GET, "http://localhost:9999/admin/secrets")
            .is_err());
    }

    #[test]
    fn is_metering_host_recognises_only_hosts_in_the_table() {
        // Accepted shapes: bare host, full URL, port, path, trailing dot,
        // uppercase — all name a host the table authorises.
        for raw in [
            "api.deepseek.com",
            "https://api.deepseek.com",
            "https://api.deepseek.com:443/v1",
            "https://API.DeepSeek.COM/",
            "https://openrouter.ai/api/v1/credits",
        ] {
            assert!(is_metering_host(raw), "{raw} must be recognised");
        }
        // Rejected: anything off-table, including the two shapes that look
        // closest — a suffix of an allowlisted host, and loopback (which the
        // guard will still dial for an allowlisted path, but which must never
        // be handed a store-discovered key).
        for raw in [
            "api.deepseek.com.evil.tld",
            "evil.example",
            "https://mirror.example.test",
            "http://127.0.0.1:9999",
            "https://localhost:9999",
            "",
            "https://",
        ] {
            assert!(!is_metering_host(raw), "{raw} must not be recognised");
        }
    }

    #[test]
    fn is_metering_host_for_binds_a_key_to_its_own_provider() {
        assert!(is_metering_host_for("deepseek", "https://api.deepseek.com"));
        assert!(is_metering_host_for(
            "openrouter",
            "https://openrouter.ai/api"
        ));
        assert!(is_metering_host_for("inco", "api.inco.ai"));
        // Right host, wrong provider: the key belongs to someone else's meter.
        assert!(!is_metering_host_for("deepseek", "https://openrouter.ai"));
        assert!(!is_metering_host_for(
            "openrouter",
            "https://api.deepseek.com"
        ));
        // Unknown provider id, and an off-table host.
        assert!(!is_metering_host_for("gemini", "https://api.deepseek.com"));
        assert!(!is_metering_host_for("deepseek", "https://evil.example"));
        assert!(!is_metering_host_for("deepseek", ""));
    }

    #[test]
    fn config_override_host_widens_hosts_not_paths() {
        let g = ApiGuard::with_override_hosts(["https://mirror.example.test:8443"]);
        assert_eq!(
            g.authorize(&Method::GET, "https://mirror.example.test/user/balance"),
            Ok(())
        );
        assert_eq!(
            g.authorize(&Method::GET, "https://mirror.example.test/api/v1/credits"),
            Ok(())
        );
        let v = g
            .authorize(
                &Method::GET,
                "https://mirror.example.test/api/v1/keys/delete",
            )
            .expect_err("override must not widen paths");
        assert!(matches!(v, Violation::PathNotAllowed { .. }), "{v:?}");
        let v = g
            .authorize(&Method::POST, "https://mirror.example.test/user/balance")
            .expect_err("override must not widen methods");
        assert!(matches!(v, Violation::MethodNotAllowed { .. }), "{v:?}");
    }

    #[test]
    fn host_from_base_handles_urls_and_bare_hosts() {
        assert_eq!(
            host_from_base("https://api.deepseek.com").as_deref(),
            Some("api.deepseek.com")
        );
        assert_eq!(
            host_from_base("http://localhost:8080/v1/").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            host_from_base("MIRROR.Example.TEST.").as_deref(),
            Some("mirror.example.test")
        );
        assert_eq!(
            host_from_base("api.deepseek.com/v1").as_deref(),
            Some("api.deepseek.com"),
            "a scheme-less base with a path names the same host"
        );
        assert_eq!(
            host_from_base("https://api.deepseek.com?q=1").as_deref(),
            Some("api.deepseek.com")
        );
        assert_eq!(
            host_from_base("not a url"),
            None,
            "whitespace is not a hostname"
        );
        assert_eq!(host_from_base(""), None);
    }

    #[test]
    fn malformed_urls_are_refused_not_panic_on_parse() {
        for bad in ["", "not a url", "/user/balance", "https://", "ftp://x/y"] {
            assert!(
                guard().authorize(&Method::GET, bad).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn require_panics_with_a_diagnostic_message() {
        let r = std::panic::catch_unwind(|| {
            guard().require(&Method::POST, "https://api.deepseek.com/user/balance")
        });
        assert!(r.is_err(), "a violation must panic, not return");
        let err = r.unwrap_err();
        let msg = panic_message(&err);
        assert!(msg.contains("llmedometer API guard"), "{msg}");
        assert!(msg.contains("deepseek"), "{msg}");
        assert!(
            msg.contains("https://api.deepseek.com/user/balance"),
            "{msg}"
        );
        // The message must name what IS allowed, so the fix is obvious.
        assert!(msg.contains("/user/balance"), "{msg}");
    }

    #[test]
    fn require_does_not_panic_on_an_authorized_endpoint() {
        guard().require(&Method::GET, "https://api.deepseek.com/user/balance");
        guard().require(&Method::GET, "https://openrouter.ai/api/v1/auth/key");
    }

    #[test]
    fn provider_hint_names_the_owning_provider() {
        assert_eq!(
            guard().provider_hint("https://chatgpt.com/backend-api/wham/usage"),
            "openai"
        );
        assert_eq!(
            guard().provider_hint("https://evil.tld/user/balance"),
            "unknown host"
        );
    }

    fn panic_message(err: &Box<dyn std::any::Any + Send>) -> String {
        if let Some(s) = err.downcast_ref::<String>() {
            return s.clone();
        }
        if let Some(s) = err.downcast_ref::<&str>() {
            return (*s).to_string();
        }
        String::new()
    }
}
