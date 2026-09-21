//! The `Provider` trait — the extension seam.
//!
//! Adding a provider means: implement this trait against that provider's real
//! data surface, declare your `Capabilities`, and register yourself. No display
//! module or core type changes.

use crate::meter::{Capabilities, MeterReading};
use thiserror::Error;

/// Shared context for a fetch: the HTTP client, timeout, and identity.
///
/// Kept in core so the trait is self-contained; providers receive this by
/// reference and do their own request building.
#[derive(Debug, Clone)]
pub struct FetchContext {
    /// A shared, already-configured blocking HTTP client (timeouts, UA baked in).
    pub client: reqwest::blocking::Client,
    /// Per-request timeout, applied on top of the client default.
    pub timeout: std::time::Duration,
    /// User-Agent sent by llmedomed (providers may override).
    pub user_agent: String,
}

impl FetchContext {
    pub fn new(user_agent: String) -> anyhow::Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(user_agent.clone())
            // Never pool idle connections: between poll cycles the daemon
            // must not hold a standing keep-alive socket to a provider host
            // (it would masquerade as user traffic in `ss` output).
            .pool_max_idle_per_host(0)
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        Ok(Self {
            client,
            timeout: std::time::Duration::from_secs(15),
            user_agent,
        })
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
