//! Inco (inco.ai) provider — status-only.
//!
//! Inco is an inference provider (OpenAI- and Anthropic-compatible) with **no
//! usage/billing endpoint**: the account balance only exists on the dashboard,
//! behind an account cookie, not the API key. So the meter probes the free
//! `GET {base}/v1/models` endpoint and reads the account state from the HTTP
//! status — it never invents a balance number.
//!
//! This is the closest analogue to DeepSeek (API-key + base_url), except the
//! surface is status-only rather than a balance. The `/v1/models` endpoint is
//! the same inference surface a harness talks to, so its TCP traffic is exactly
//! what the socket-level activity signal watches — no separate usage host.
//!
//! Status mapping:
//!   200 -> Active (key valid, account good)
//!   401/403 -> Auth error (key missing/invalid)
//!   402 -> RateLimited (empty balance / payment required)
//!   429 -> RateLimited (throttled)
//!   other -> Http error (degrades to status Unknown in the loop)

use crate::creds;
use llmedometer_core::config::IncoCfg;
use llmedometer_core::meter::{Capabilities, MeterReading, Status};
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};

const DEFAULT_BASE: &str = "https://api.inco.ai";

pub struct IncoProvider {
    api_key: String,
    base_url: String,
    display_name: String,
}

impl IncoProvider {
    pub fn new(api_key: String, base_url: Option<String>, display_name: Option<String>) -> Self {
        Self {
            api_key,
            base_url: base_url.unwrap_or_else(|| DEFAULT_BASE.to_string()),
            display_name: display_name.unwrap_or_else(|| "Inco".to_string()),
        }
    }

    /// Resolve the API key: config `api_key`, then `INCO_API_KEY`, then the
    /// auth stores agents already write. See [`crate::creds::resolve_api_key`].
    pub fn resolve_key(cfg: &IncoCfg) -> Result<String, ProviderError> {
        creds::resolve_api_key(
            "inco",
            "INCO_API_KEY",
            cfg.api_key.clone(),
            cfg.credentials_path.clone(),
            cfg.base_url.clone(),
        )
    }

    fn fetch_inner(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        let url = format!("{}/v1/models", self.base_url);
        let resp = ctx
            .get(&url)
            .timeout(ctx.timeout)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "application/json")
            .send()
            .map_err(ProviderError::from)?;

        let status = resp.status();
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return Err(ProviderError::Auth(
                "401/403 — Inco API key is missing or invalid".into(),
            ));
        }
        if status == reqwest::StatusCode::PAYMENT_REQUIRED {
            // 402 "Payment Required" — the account has no balance.
            return Ok(
                self.status_reading(Status::RateLimited, "balance empty (402 payment required)")
            );
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::RateLimited(
                "Inco endpoint is rate-limiting; back off and retry".into(),
            ));
        }
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                detail: truncate(&body, 200),
            });
        }
        // 200: the key is valid and the account is good.
        Ok(self.status_reading(Status::Active, "account active"))
    }

    /// A status-only reading: no windows, no balance — the account state is the
    /// whole story (Inco has no usage/billing API).
    fn status_reading(&self, status: Status, note: &str) -> MeterReading {
        MeterReading {
            provider: "inco".into(),
            display_name: self.display_name.clone(),
            fetched_at: chrono::Utc::now(),
            windows: vec![],
            balance: None,
            status,
            notes: vec![note.into()],
            capabilities: Capabilities::default(),
        }
    }
}

impl Provider for IncoProvider {
    fn id(&self) -> &'static str {
        "inco"
    }
    fn name(&self) -> String {
        self.display_name.clone()
    }
    fn capabilities(&self) -> Capabilities {
        // Status-only: nothing numeric is reported.
        Capabilities::default()
    }
    fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        self.fetch_inner(ctx)
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let cut: String = s.chars().take(n).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_key_from_config() {
        let cfg = IncoCfg {
            api_key: Some("sk-inco-test".into()),
            ..Default::default()
        };
        assert_eq!(IncoProvider::resolve_key(&cfg).unwrap(), "sk-inco-test");
    }

    #[test]
    fn missing_key_is_auth_error() {
        // `ENV_LOCK` (via `creds::env_guard`): the key vars are process-global
        // and `cargo test` runs every module's tests on one process's threads,
        // so an un-locked `remove_var` here can race a sibling test that
        // expects its own key to still be set.
        let _env = crate::creds::env_guard();
        std::env::remove_var("INCO_API_KEY");
        let cfg = IncoCfg::default();
        assert!(matches!(
            IncoProvider::resolve_key(&cfg),
            Err(ProviderError::Auth(_))
        ));
    }

    #[test]
    fn status_reading_is_status_only() {
        let p = IncoProvider::new("sk-test".into(), None, None);
        let r = p.status_reading(Status::Active, "account active");
        assert_eq!(r.provider, "inco");
        assert_eq!(r.status, Status::Active);
        assert!(
            r.windows.is_empty(),
            "no windows for a status-only provider"
        );
        assert!(r.balance.is_none(), "no balance invented");
        assert!(!r.capabilities.reports_balance);
        assert!(!r.capabilities.reports_fraction);
    }

    #[test]
    fn empty_key_filter_treated_as_missing() {
        let _env = crate::creds::env_guard();
        let cfg = IncoCfg {
            api_key: Some("   ".into()),
            ..Default::default()
        };
        std::env::remove_var("INCO_API_KEY");
        assert!(matches!(
            IncoProvider::resolve_key(&cfg),
            Err(ProviderError::Auth(_))
        ));
    }
}
