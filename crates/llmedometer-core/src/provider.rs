//! The `Provider` trait — the extension seam.
//!
//! Adding a provider means: implement this trait against that provider's real
//! data surface, declare your `Capabilities`, and register yourself. No display
//! module or core type changes.

use crate::config::Config;
use crate::guard::{host_from_base, ApiGuard};
use crate::meter::{Capabilities, MeterReading};
use reqwest::Method;
use thiserror::Error;

/// Shared context for a fetch: the guarded HTTP client, timeout, and identity.
///
/// Kept in core so the trait is self-contained; providers receive this by
/// reference and build their own requests — but only *through* [`FetchContext::get`],
/// which is the one place a provider request can be created.
///
/// The HTTP client is deliberately **private**: there is no way for a provider
/// (or future code) to obtain a `reqwest::Client` and put a credential on the
/// wire past the guard. Every request must come from [`FetchContext::get`],
/// which returns a [`GuardedRequest`] exposing only the read-only builder
/// methods metering needs.
#[derive(Debug, Clone)]
pub struct FetchContext {
    client: reqwest::blocking::Client,
    guard: ApiGuard,
    /// Per-request timeout, applied on top of the client default.
    pub timeout: std::time::Duration,
    /// User-Agent sent by llmedomed (providers may override).
    pub user_agent: String,
}

impl FetchContext {
    /// Standard context: only the built-in endpoints at their documented hosts.
    pub fn new(user_agent: String) -> anyhow::Result<Self> {
        Self::with_guard(user_agent, ApiGuard::standard())
    }

    /// Context that also accepts hosts the user named in a `base_url` override
    /// (`~/.config/llmedometer/config.toml`). Path and method allowlists are
    /// unaffected — an override widens *where* metering may be read, never
    /// *what* may be called.
    pub fn for_config(user_agent: String, cfg: &Config) -> anyhow::Result<Self> {
        let hosts: Vec<String> = cfg
            .providers
            .iter()
            .filter_map(|p| p.base_url())
            .filter_map(|b| host_from_base(b))
            .collect();
        Self::with_guard(user_agent, ApiGuard::with_override_hosts(hosts))
    }

    pub fn with_guard(user_agent: String, guard: ApiGuard) -> anyhow::Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(user_agent.clone())
            // Never pool idle connections: between poll cycles the daemon
            // must not hold a standing keep-alive socket to a provider host
            // (it would masquerade as user traffic in `ss` output).
            .pool_max_idle_per_host(0)
            // A redirect would produce a second request the guard never
            // authorised, so follow none: a 3xx surfaces as an error we report
            // in the reading instead of silently re-sending a Bearer token
            // somewhere else.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        Ok(Self {
            client,
            guard,
            timeout: std::time::Duration::from_secs(15),
            user_agent,
        })
    }

    /// The guard this context enforces.
    pub fn guard(&self) -> &ApiGuard {
        &self.guard
    }

    /// Start the only kind of request llmedometer makes: an allowlisted `GET`.
    ///
    /// Authorises `url` **before** any credential is attached (see
    /// [`crate::guard`]); the built request is authorised again at `send()`.
    /// Panics on anything outside the metering allowlist.
    pub fn get(&self, url: &str) -> GuardedRequest {
        self.guard.require(&Method::GET, url);
        GuardedRequest {
            client: self.client.clone(),
            inner: self.client.get(url),
            guard: self.guard.clone(),
        }
    }
}

/// A `GET` request that has passed the API guard and can only be *read*.
///
/// Deliberately not a `Deref` to `reqwest::RequestBuilder`: exposing `method`,
/// `url`, `body`, `form`, or `json` would let a call site turn a vetted GET
/// into something the guard never saw. Only the methods metering actually uses
/// are available, and `send` re-checks the final request.
pub struct GuardedRequest {
    client: reqwest::blocking::Client,
    inner: reqwest::blocking::RequestBuilder,
    guard: ApiGuard,
}

impl GuardedRequest {
    /// Per-request timeout override.
    pub fn timeout(self, timeout: std::time::Duration) -> Self {
        Self {
            client: self.client,
            inner: self.inner.timeout(timeout),
            guard: self.guard,
        }
    }

    /// Attach one header.
    ///
    /// `key` is `&'static str` by design: every header llmedometer sends is a
    /// literal in this repo, and refusing a runtime-built name keeps the
    /// surface small enough to audit.
    pub fn header(self, key: &'static str, value: impl AsRef<str>) -> Self {
        Self {
            client: self.client,
            inner: self.inner.header(key, value.as_ref()),
            guard: self.guard,
        }
    }

    /// Attach an `Authorization: Bearer <token>` header.
    pub fn bearer_auth<T>(self, token: T) -> Self
    where
        T: std::fmt::Display + AsRef<str>,
    {
        Self {
            client: self.client,
            inner: self.inner.bearer_auth(token),
            guard: self.guard,
        }
    }

    /// Authorise the *built* request (URL as reqwest will actually send it,
    /// including any query) and then send it.
    ///
    /// # Panics
    /// If the finished request is outside the metering allowlist. Nothing is
    /// put on the wire in that case.
    pub fn send(self) -> Result<reqwest::blocking::Response, reqwest::Error> {
        let Self {
            client,
            inner,
            guard,
        } = self;
        let request = match inner.build() {
            Ok(request) => request,
            // The request cannot even be built, so it cannot be verified.
            // Fail closed rather than sending something unchecked.
            Err(e) => panic!(
                "llmedometer API guard: request could not be built for verification, refusing \
                 to send it unchecked: {e}"
            ),
        };
        guard.require_request(&request);
        client.execute(request)
    }
}

/// Errors a provider can return. Every variant degrades to a `status: Unknown`
/// reading rather than crashing the loop.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("authentication failed or credential missing: {0}")]
    Auth(String),

    #[error("HTTP {status}: {detail}")]
    Http { status: u16, detail: String },

    #[error("rate limited by provider: {0}")]
    RateLimited(String),

    #[error("could not parse provider response: {0}")]
    Parse(String),

    #[error("transport/IO error: {0}")]
    Io(#[from] reqwest::Error),
}

/// Implemented once per provider.
pub trait Provider {
    /// Stable machine id (used as the `MeterReading::provider` key), e.g. `"anthropic"`.
    fn id(&self) -> &'static str;

    /// Human name, e.g. `"Anthropic (Claude Max)"`.
    fn name(&self) -> String;

    /// What this provider can report.
    fn capabilities(&self) -> Capabilities;

    /// Hit the provider's real surface and translate to a reading.
    fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError>;
}
