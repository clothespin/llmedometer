//! OpenRouter provider (credit balance + optional per-key credit limit).
//!
//! Data surface:
//! * `GET https://openrouter.ai/api/v1/auth/key` — the key's own view:
//!   `limit` (credit limit or `null` = unlimited), `limit_remaining` (remaining
//!   credits, or `null`), `limit_reset` (`"daily"`/`"weekly"`/`"monthly"`/
//!   `null`), `usage`, `usage_daily`/`weekly`/`monthly`, `is_free_tier`.
//! * `GET https://openrouter.ai/api/v1/credits` — the account's credits
//!   (`{"data":{"total_credits":…, "total_usage":…}}`), used as a fallback
//!   when the key endpoint isn't reachable.
//!
//! When a credit `limit` is set we report a **window** (used = limit −
//! remaining) so the gauge reads as a fraction; when there's no limit we
//! report a **balance** (the remaining credits), since a wallet with no
//! denominator has no meaningful percentage. The `limit_reset` period is kept
//! as a note — OpenRouter doesn't give an absolute reset timestamp on these
//! endpoints, so we don't invent one.

use crate::creds;
use llmedometer_core::config::OpenRouterCfg;
use llmedometer_core::meter::{BalanceReading, Capabilities, MeterReading, Status, WindowReading};
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};

const DEFAULT_BASE: &str = "https://openrouter.ai";

pub struct OpenRouterProvider {
    api_key: String,
    base_url: String,
    budget_usd: Option<f64>,
    display_name: String,
}

impl OpenRouterProvider {
    pub fn new(
        api_key: String,
        base_url: Option<String>,
        budget_usd: Option<f64>,
        display_name: Option<String>,
    ) -> Self {
        Self {
            api_key,
            base_url: base_url.unwrap_or_else(|| DEFAULT_BASE.to_string()),
            budget_usd,
            display_name: display_name.unwrap_or_else(|| "OpenRouter".to_string()),
        }
    }

    /// Resolve the key from config, the `OPENROUTER_API_KEY` env var, or the
    /// auth stores agents already write. See [`crate::creds::resolve_api_key`].
    pub fn resolve_key(cfg: &OpenRouterCfg) -> Result<String, ProviderError> {
        creds::resolve_api_key(
            "openrouter",
            "OPENROUTER_API_KEY",
            cfg.api_key.clone(),
            cfg.credentials_path.clone(),
            cfg.base_url.clone(),
        )
    }

    /// Fetch the key's credit limit/remaining; fall back to `/credits` if the
    /// key endpoint fails. Returns the parsed `MeterReading`.
    fn fetch_inner(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        match self.fetch_key(ctx) {
            Ok(Some(reading)) => return Ok(reading),
            // C2: an explicit "this key carries no credit limit" — both
            // `limit` and `limit_remaining` absent or `null` — is the
            // documented trigger for the `/credits` fallback, not a parse
            // failure being silently swallowed. Any other error (auth, 429,
            // HTTP, malformed body) propagates.
            Ok(None) => {}
            Err(e) => return Err(e),
        }
        // Fallback: account credits (no key limit).
        self.fetch_credits(ctx)
    }

    fn fetch_key(&self, ctx: &FetchContext) -> Result<Option<MeterReading>, ProviderError> {
        let url = format!("{}/api/v1/auth/key", self.base_url);
        let json = self.get_json(ctx, &url)?;
        parse_key(&json, self)
    }

    /// Account-credit fallback: `/credits` reports `total_credits` (the
    /// amount topped up) and `total_usage`, so the balance is
    /// `total_credits − total_usage`. A `remaining_credits` field, if the
    /// API ever provides it, wins outright.
    fn fetch_credits(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        let url = format!("{}/api/v1/credits", self.base_url);
        let json = self.get_json(ctx, &url)?;
        let data = json.get("data");
        let (remaining, topped_up) = parse_credits(data)?;
        Ok(MeterReading {
            provider: "openrouter".into(),
            display_name: self.display_name.clone(),
            fetched_at: chrono::Utc::now(),
            windows: vec![],
            balance: Some(BalanceReading {
                total: remaining,
                granted: None,
                topped_up,
                symbol: "USD".into(),
                budget: self.budget_usd,
            }),
            status: if remaining <= 0.0 {
                Status::RateLimited
            } else {
                Status::Active
            },
            notes: vec!["no credit limit set on this key".into()],
            capabilities: self.caps(),
        })
    }

    fn caps(&self) -> Capabilities {
        Capabilities {
            reports_fraction: true,
            reports_counts: true,
            reports_balance: true,
            reports_reset_time: false,
            reports_binding: true,
        }
    }

    /// GET a JSON endpoint, mapping auth/429/HTTP errors onto `ProviderError`.
    fn get_json(&self, ctx: &FetchContext, url: &str) -> Result<serde_json::Value, ProviderError> {
        let resp = ctx
            .get(url)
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
                "401/403 — OpenRouter API key is missing or invalid".into(),
            ));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::RateLimited(
                "OpenRouter is rate-limiting; back off and retry".into(),
            ));
        }
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                detail: llmedometer_core::util::truncate(&body, 200),
            });
        }
        let body: String = resp.text().map_err(ProviderError::from)?;
        serde_json::from_str(&body)
            .map_err(|e| ProviderError::Parse(format!("invalid JSON from {url}: {e}")))
    }
}

impl Provider for OpenRouterProvider {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn name(&self) -> String {
        self.display_name.clone()
    }

    fn capabilities(&self) -> Capabilities {
        self.caps()
    }

    fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        self.fetch_inner(ctx)
    }
}

/// Parse an `/auth/key` JSON payload into a `MeterReading`.
///
/// A set credit limit becomes a binding window (used = limit − remaining).
/// Otherwise a remaining-credits balance is reported (denominator optional).
///
/// `Ok(None)` is the explicit "this key sets no limit" verdict — `limit` and
/// `limit_remaining` both absent *or* both `null` — which is what tells
/// `fetch_inner` to ask `/credits`. A missing `data` object is malformed, not
/// unlimited, and stays an error.
fn parse_key(
    json: &serde_json::Value,
    prov: &OpenRouterProvider,
) -> Result<Option<MeterReading>, ProviderError> {
    let data = json.get("data");
    if data.is_none() {
        return Err(ProviderError::Parse("/auth/key returned no data".into()));
    }
    let limit = data.and_then(|d| d.get("limit")).and_then(|v| v.as_f64());
    let remaining = data
        .and_then(|d| d.get("limit_remaining"))
        .and_then(|v| v.as_f64());
    let limit_reset = data
        .and_then(|d| d.get("limit_reset"))
        .and_then(|v| v.as_str());

    // A set credit limit → a window (used = limit − remaining).
    if let (Some(lim), Some(rem)) = (limit, remaining) {
        let used = (lim - rem).max(0.0);
        let status = if rem <= 0.0 {
            Status::RateLimited
        } else if used / lim.max(1e-9) >= 0.8 {
            Status::Warning
        } else {
            Status::Active
        };
        let mut notes = Vec::new();
        if data
            .and_then(|d| d.get("is_free_tier"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            notes.push("free tier key (usage limits apply)".into());
        }
        if let Some(r) = limit_reset {
            notes.push(format!("limit resets {r}"));
        }
        notes.push(format!("credit limit ${lim:.2}, ${rem:.2} remaining"));
        let win = WindowReading::from_limit("credit limit", used, lim, None, true);
        return Ok(Some(MeterReading {
            provider: "openrouter".into(),
            display_name: prov.display_name.clone(),
            fetched_at: chrono::Utc::now(),
            windows: vec![win],
            balance: None,
            status,
            notes,
            capabilities: prov.caps(),
        }));
    }

    // No credit limit set → report the remaining-credits balance instead.
    // We don't know the account total from this endpoint, so the balance is
    // the remaining amount (a wallet with no denominator).
    if let Some(rem) = remaining {
        return Ok(Some(MeterReading {
            provider: "openrouter".into(),
            display_name: prov.display_name.clone(),
            fetched_at: chrono::Utc::now(),
            windows: vec![],
            balance: Some(BalanceReading {
                total: rem,
                granted: None,
                topped_up: None,
                symbol: "USD".into(),
                budget: prov.budget_usd,
            }),
            status: Status::Active,
            notes: vec!["no credit limit set on this key".into()],
            capabilities: prov.caps(),
        }));
    }

    // Neither `limit` nor `limit_remaining` was reported (absent or `null`):
    // the key is unlimited, so `/credits` is the meter to read.
    Ok(None)
}

/// Parse the `/credits` `data` object into `(balance, topped_up)`.
///
/// The live schema is `{"total_credits":…, "total_usage":…}` — `total_credits`
/// is the topped-up amount, so the balance is `total − used` (floored at
/// zero). A `remaining_credits` field, if the API ever returns one, wins
/// outright.
fn parse_credits(data: Option<&serde_json::Value>) -> Result<(f64, Option<f64>), ProviderError> {
    let data = data.ok_or_else(|| ProviderError::Parse("/credits returned no data".into()))?;
    if let Some(r) = data.get("remaining_credits").and_then(|v| v.as_f64()) {
        return Ok((r, data.get("total_credits").and_then(|v| v.as_f64())));
    }
    let total = data
        .get("total_credits")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| ProviderError::Parse("/credits returned no credit fields".into()))?;
    let used = data
        .get("total_usage")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    Ok(((total - used).max(0.0), Some(total)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmedometer_core::config::OpenRouterCfg;

    fn prov(budget: Option<f64>) -> OpenRouterProvider {
        OpenRouterProvider::new("sk-or-test".into(), None, budget, None)
    }

    /// Wrap a `data` payload the way the `/auth/key` response delivers it.
    fn payload(d: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "data": d })
    }

    #[test]
    fn credit_limit_becomes_binding_window() {
        let v = payload(serde_json::json!({
            "label": "test",
            "limit": 100.0,
            "limit_remaining": 25.5,
            "limit_reset": "weekly",
            "usage": 74.5,
            "is_free_tier": false
        }));
        let r = parse_key(&v, &prov(None)).unwrap().unwrap();
        assert_eq!(r.windows.len(), 1);
        let w = &r.windows[0];
        assert!(w.is_binding);
        assert!((w.used_fraction - 0.745).abs() < 1e-9); // 74.5/100
        assert!(r.notes.iter().any(|n| n.contains("credit limit $100.00")));
        assert!(r.notes.iter().any(|n| n.contains("limit resets weekly")));
        assert_eq!(r.status, Status::Active);
    }

    #[test]
    fn no_limit_with_remaining_no_budget() {
        let v =
            payload(serde_json::json!({ "limit": null, "limit_remaining": 12.0, "usage": 40.0 }));
        let r = parse_key(&v, &prov(None)).unwrap().unwrap();
        assert!(r.windows.is_empty());
        let b = r.balance.expect("expected balance");
        assert!((b.total - 12.0).abs() < 1e-9);
        assert!(b.budget.is_none());
        assert_eq!(r.status, Status::Active);
        assert!(r.notes.iter().any(|n| n.contains("no credit limit set")));
    }

    #[test]
    fn no_limit_with_remaining_carries_budget() {
        let v =
            payload(serde_json::json!({ "limit": null, "limit_remaining": 12.0, "usage": 40.0 }));
        let r = parse_key(&v, &prov(Some(60.0))).unwrap().unwrap();
        let b = r.balance.expect("expected balance");
        assert!((b.budget.unwrap() - 60.0).abs() < 1e-9);
    }

    #[test]
    fn free_tier_noted() {
        let v = payload(serde_json::json!({
            "limit": 50.0, "limit_remaining": 5.0, "usage": 45.0, "is_free_tier": true
        }));
        let r = parse_key(&v, &prov(None)).unwrap().unwrap();
        assert!(r.notes.iter().any(|n| n.contains("free tier")));
    }

    #[test]
    fn near_limit_is_warning() {
        let v =
            payload(serde_json::json!({ "limit": 100.0, "limit_remaining": 10.0, "usage": 90.0 }));
        let r = parse_key(&v, &prov(None)).unwrap().unwrap();
        assert_eq!(r.status, Status::Warning);
    }

    #[test]
    fn exhausted_limit_is_ratelimited() {
        let v =
            payload(serde_json::json!({ "limit": 100.0, "limit_remaining": 0.0, "usage": 100.0 }));
        let r = parse_key(&v, &prov(None)).unwrap().unwrap();
        assert_eq!(r.status, Status::RateLimited);
    }

    #[test]
    fn no_limit_at_all_is_the_explicit_unlimited_verdict() {
        // C2: neither `limit` nor `limit_remaining` is the documented trigger
        // for the `/credits` fallback, so it is `Ok(None)` — a verdict, not a
        // parse error for `fetch_inner` to swallow.
        let v = payload(serde_json::json!({ "label": "x" }));
        assert!(parse_key(&v, &prov(None)).unwrap().is_none());
        let v = payload(serde_json::json!({ "limit": null, "limit_remaining": null }));
        assert!(parse_key(&v, &prov(None)).unwrap().is_none());
    }

    #[test]
    fn a_payload_without_data_is_still_an_error() {
        // Malformed is not unlimited: an absent `data` object stays `Err` so it
        // surfaces as a parse failure instead of silently changing endpoints.
        let err = parse_key(&serde_json::json!({ "label": "x" }), &prov(None)).unwrap_err();
        assert!(matches!(err, ProviderError::Parse(_)), "{err:?}");
    }

    #[test]
    fn credits_fallback_subtracts_usage_from_total() {
        // `/credits` shape: `total_credits` is the topped-up amount,
        // `total_usage` is spent — balance is the difference.
        let data = serde_json::json!({ "total_credits": 50.0, "total_usage": 8.19 });
        let (balance, topped) = parse_credits(Some(&data)).unwrap();
        assert!((balance - 41.81).abs() < 1e-9);
        assert!((topped.unwrap() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn credits_fallback_missing_usage_is_full_total() {
        let data = serde_json::json!({ "total_credits": 50.0 });
        let (balance, _) = parse_credits(Some(&data)).unwrap();
        assert!((balance - 50.0).abs() < 1e-9);
    }

    #[test]
    fn credits_fallback_never_negative() {
        let data = serde_json::json!({ "total_credits": 5.0, "total_usage": 50.0 });
        let (balance, _) = parse_credits(Some(&data)).unwrap();
        assert_eq!(balance, 0.0);
    }

    #[test]
    fn credits_explicit_remaining_wins() {
        let data = serde_json::json!({ "remaining_credits": 12.0, "total_credits": 50.0 });
        let (balance, _) = parse_credits(Some(&data)).unwrap();
        assert!((balance - 12.0).abs() < 1e-9);
    }

    #[test]
    fn credits_no_fields_is_parse_error() {
        assert!(parse_credits(Some(&serde_json::json!({ "label": "x" }))).is_err());
        assert!(parse_credits(None).is_err());
    }

    #[test]
    fn resolve_key_from_config() {
        let cfg = OpenRouterCfg {
            api_key: Some("k".into()),
            ..Default::default()
        };
        assert_eq!(OpenRouterProvider::resolve_key(&cfg).unwrap(), "k");
    }

    #[test]
    fn resolve_key_missing_errors() {
        // `ENV_LOCK` (via `creds::env_guard`): the key vars are process-global
        // and `cargo test` runs every module's tests on one process's threads.
        let _env = crate::creds::env_guard();
        let cfg = OpenRouterCfg::default();
        std::env::remove_var("OPENROUTER_API_KEY");
        assert!(OpenRouterProvider::resolve_key(&cfg).is_err());
    }
}
