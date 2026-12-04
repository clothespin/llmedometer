//! OpenAI / ChatGPT provider.
//!
//! Data surface: the ChatGPT *WHAM* usage endpoint —
//! `GET https://chatgpt.com/backend-api/wham/usage` — the same internal
//! endpoint the Codex CLI reads for rate-limit windows. Auth is the ChatGPT
//! subscription OAuth token plus the `ChatGPT-Account-Id` header; a plain
//! OpenAI platform API key is **not** accepted here (this is the *consumer
//! subscription* surface, not the platform API).
//!
//! The response is **undocumented and evolving**. We read the stable-ish
//! `rate_limit.primary_window` / `secondary_window` (each a `Window`) and the
//! optional `rate_limit.additional_rate_limits[]`, and degrade any missing or
//! renamed field to `None` rather than failing. We also accept the older
//! `percent_left` spelling (100 − used) in case a client build predates
//! `used_percent`. See the "honesty" rules in the README.

use chrono::{DateTime, Utc};
use llmedometer_core::config::OpenAiCfg;
use llmedometer_core::meter::{BalanceReading, Capabilities, MeterReading, Status, WindowReading};
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};

const DEFAULT_BASE: &str = "https://chatgpt.com";

pub struct OpenAiProvider {
    access_token: String,
    account_id: String,
    base_url: String,
    display_name: String,
}

impl OpenAiProvider {
    pub fn new(
        access_token: String,
        account_id: String,
        base_url: Option<String>,
        display_name: Option<String>,
    ) -> Self {
        Self {
            access_token,
            account_id,
            base_url: base_url.unwrap_or_else(|| DEFAULT_BASE.to_string()),
            display_name: display_name.unwrap_or_else(|| "ChatGPT".to_string()),
        }
    }

    /// Resolve the ChatGPT OAuth access token + account id from an explicit
    /// config value, environment variables, or a Codex credentials file.
    pub fn resolve_creds(cfg: &OpenAiCfg) -> Result<(String, String), ProviderError> {
        let token = cfg
            .access_token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                std::env::var("OPENAI_ACCESS_TOKEN")
                    .ok()
                    .filter(|t| !t.trim().is_empty())
            })
            .or_else(|| Self::token_from_creds_file())
            .ok_or_else(|| {
                ProviderError::Auth(
                    "no ChatGPT access token found — set `access_token` in config, the \
                     OPENAI_ACCESS_TOKEN env var, or log in with `codex login` \
                     (~/.codex/auth.json)"
                        .into(),
                )
            })?;

        let account = cfg
            .account_id
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                std::env::var("OPENAI_ACCOUNT_ID")
                    .ok()
                    .filter(|t| !t.trim().is_empty())
            })
            .or_else(|| Self::account_from_creds_file())
            .ok_or_else(|| {
                ProviderError::Auth(
                    "no ChatGPT account id found — set `account_id` in config, the \
                     OPENAI_ACCOUNT_ID env var, or log in with `codex login` \
                     (~/.codex/auth.json)"
                        .into(),
                )
            })?;

        Ok((token, account))
    }

    fn creds_path() -> String {
        match dirs::home_dir() {
            Some(h) => h
                .join(".codex")
                .join("auth.json")
                .to_string_lossy()
                .into_owned(),
            None => ".codex/auth.json".to_string(),
        }
    }

    fn creds_file() -> Option<serde_json::Value> {
        let path = Self::creds_path();
        let raw = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn token_from_creds_file() -> Option<String> {
        let v = Self::creds_file()?;
        v.get("tokens")
            .and_then(|t| t.get("access_token"))
            .and_then(|a| a.as_str())
            .or_else(|| v.get("access_token").and_then(|a| a.as_str()))
            .map(str::to_string)
            .filter(|t| !t.trim().is_empty())
    }

    fn account_from_creds_file() -> Option<String> {
        let v = Self::creds_file()?;
        v.get("tokens")
            .and_then(|t| t.get("account_id"))
            .and_then(|a| a.as_str())
            .or_else(|| v.get("account_id").and_then(|a| a.as_str()))
            .map(str::to_string)
            .filter(|t| !t.trim().is_empty())
    }

    fn fetch_inner(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        let url = format!("{}/backend-api/wham/usage", self.base_url);
        let resp = ctx
            .get(&url)
            .timeout(ctx.timeout)
            .header("Authorization", format!("Bearer {}", self.access_token))
            .header("ChatGPT-Account-Id", &self.account_id)
            .header("Accept", "application/json")
            .send()
            .map_err(ProviderError::from)?;

        let status = resp.status();
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return Err(ProviderError::Auth(
                "401/403 — access token expired or account id wrong; run `codex login` to \
                 refresh the ChatGPT OAuth token"
                    .into(),
            ));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::RateLimited(
                "WHAM usage endpoint is rate-limiting; back off and retry".into(),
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
        let json: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| ProviderError::Parse(format!("invalid JSON from wham/usage: {e}")))?;
        Ok(parse_usage(&json, &self.display_name))
    }
}

impl Provider for OpenAiProvider {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn name(&self) -> String {
        self.display_name.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            reports_fraction: true,
            reports_counts: true,
            reports_balance: false,
            reports_reset_time: true,
            reports_binding: true,
        }
    }

    fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        self.fetch_inner(ctx)
    }
}

fn parse_usage(json: &serde_json::Value, display_name: &str) -> MeterReading {
    let mut windows: Vec<WindowReading> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut balance: Option<BalanceReading> = None;
    let mut status = Status::Unknown;

    let rate_limit = json.get("rate_limit");

    // Allowed flag / limit-reached drive the coarse status.
    let allowed = rate_limit
        .and_then(|r| r.get("allowed"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let limit_reached = rate_limit
        .and_then(|r| r.get("limit_reached"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Plan type (nice to show, cheap to grab).
    if let Some(plan) = json.get("plan_type").and_then(|v| v.as_str()) {
        if !plan.is_empty() {
            notes.push(format!("plan: {plan}"));
        }
    }

    // Primary window.
    if let Some(w) = rate_limit.and_then(|r| r.get("primary_window")) {
        if let Some(win) = window_from(w, "primary window", true) {
            windows.push(win);
        }
    }
    // Secondary window, if the plan has one.
    if let Some(w) = rate_limit.and_then(|r| r.get("secondary_window")) {
        if let Some(win) = window_from(w, "secondary window", false) {
            windows.push(win);
        }
    }
    // Per-model caps (e.g. "Codex Spark 5-hour").
    if let Some(arr) = rate_limit
        .and_then(|r| r.get("additional_rate_limits"))
        .and_then(|a| a.as_array())
    {
        for item in arr {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .or_else(|| item.get("id").and_then(|v| v.as_str()))
                .unwrap_or("model limit");
            if let Some(pw) = item.get("primary_window") {
                if let Some(win) = window_from(pw, title, false) {
                    windows.push(win);
                }
            }
        }
    }

    // Credits / balance, if the account has paid overage.
    if let Some(c) = rate_limit.and_then(|r| r.get("credits")) {
        let bal = c.get("balance").and_then(|v| v.as_str());
        if let Some(b) = bal {
            if let Some(amount) = parse_money(b) {
                balance = Some(BalanceReading {
                    total: amount,
                    granted: None,
                    topped_up: None,
                    symbol: "USD".into(),
                    budget: None,
                });
            }
        }
        if c.get("has_credits").and_then(|v| v.as_bool()) == Some(true) {
            notes.push("paid overage credits: enabled".into());
        }
        if c.get("overage_limit_reached").and_then(|v| v.as_bool()) == Some(true) {
            status = status.max(Status::RateLimited);
        }
    }

    // Banked rate-limit resets (a heads-up, not a window).
    if let Some(n) = rate_limit
        .and_then(|r| r.get("rate_limit_reset_credits"))
        .and_then(|c| c.get("available_count"))
        .and_then(|v| v.as_u64())
    {
        if n > 0 {
            notes.push(format!("{n} banked rate-limit reset(s) available"));
        }
    }

    // Derive a coarse status from the windows if the provider didn't say.
    let max_used = windows
        .iter()
        .map(|w| w.used_fraction)
        .fold(0.0f64, f64::max);
    if !allowed || limit_reached || max_used >= 1.0 {
        status = status.max(Status::RateLimited);
    } else if max_used >= 0.8 {
        status = status.max(Status::Warning);
    } else if !windows.is_empty() {
        status = status.max(Status::Active);
    }

    MeterReading {
        provider: "openai".into(),
        display_name: display_name.to_string(),
        fetched_at: Utc::now(),
        windows,
        balance,
        status,
        notes,
        capabilities: Capabilities {
            reports_fraction: true,
            reports_counts: true,
            reports_balance: false,
            reports_reset_time: true,
            reports_binding: true,
        },
    }
}

/// Read one WHAM `Window` object (`used_percent`, `reset_at`, ...) into a
/// `WindowReading`. Returns `None` when there's no usable used-percent.
fn window_from(w: &serde_json::Value, label: &str, is_binding: bool) -> Option<WindowReading> {
    if w.is_null() {
        return None;
    }
    let used = window_used_percent(w)?;
    let reset = window_reset(w);
    Some(WindowReading::from_percent(label, used, reset, is_binding))
}

/// Accept both the current `used_percent` (0–100 used) and the legacy
/// `percent_left` (0–100 remaining) spellings.
fn window_used_percent(w: &serde_json::Value) -> Option<f64> {
    if let Some(p) = w.get("used_percent").and_then(|v| v.as_f64()) {
        return Some(p);
    }
    w.get("percent_left")
        .and_then(|v| v.as_f64())
        .map(|p| 100.0 - p)
}

/// Reset time from `reset_at` (unix seconds) or `reset_after_seconds` (relative).
fn window_reset(w: &serde_json::Value) -> Option<DateTime<Utc>> {
    if let Some(ts) = w.get("reset_at").and_then(|v| v.as_i64()) {
        return DateTime::<Utc>::from_timestamp(ts, 0);
    }
    if let Some(after) = w.get("reset_after_seconds").and_then(|v| v.as_i64()) {
        return Utc::now().checked_add_signed(chrono::Duration::seconds(after));
    }
    None
}

/// Parse a dollar string like `"$4.20"` or `"-$4.20"` into a plain number.
///
/// The sign survives: a negative credit balance (a refund owed, an overage
/// below zero) must not be reported as money in hand. The `-` is read from
/// its position *before* the first digit, so the `$`/`,`/`.` scaffolding
/// around the number is ignored either way.
fn parse_money(s: &str) -> Option<f64> {
    let mut negative = false;
    let mut digits = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' {
            digits.push(c);
        } else if c == '-' && digits.is_empty() {
            negative = true;
        }
    }
    if digits.is_empty() || digits == "." {
        return None;
    }
    let value = digits.parse::<f64>().ok()?;
    Some(if negative { -value } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A representative WHAM usage payload (shape from the Codex CLI / docs).
    fn sample() -> serde_json::Value {
        serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 27,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 13140,
                    "reset_at": 1782770922
                },
                "secondary_window": {
                    "used_percent": 9,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 584279,
                    "reset_at": 1784530149
                },
                "additional_rate_limits": [
                    { "id": "codex-spark", "title": "Codex Spark 5-hour",
                      "primary_window": { "used_percent": 40, "reset_at": 1782770922 } }
                ],
                "credits": { "has_credits": false, "balance": null },
                "rate_limit_reset_credits": { "available_count": 3 }
            }
        })
    }

    #[test]
    fn parses_windows_and_resets() {
        let r = parse_usage(&sample(), "ChatGPT (OpenAI)");
        let labels: Vec<&str> = r.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["primary window", "secondary window", "Codex Spark 5-hour"]
        );
        // Primary is binding and 27%.
        assert!(r.windows[0].is_binding);
        assert!((r.windows[0].used_fraction - 0.27).abs() < 1e-9);
        // Reset parsed from reset_at.
        assert!(r.windows[0].reset_at.is_some());
    }

    #[test]
    fn headline_prefers_binding_window() {
        let r = parse_usage(&sample(), "ChatGPT");
        let h = r.headline_window().unwrap();
        assert!(h.is_binding);
        assert!((h.used_fraction - 0.27).abs() < 1e-9);
    }

    #[test]
    fn active_status_when_under_limit() {
        let r = parse_usage(&sample(), "ChatGPT");
        assert_eq!(r.status, Status::Active);
    }

    #[test]
    fn limit_reached_maps_to_ratelimited() {
        let mut v = sample();
        v["rate_limit"]["limit_reached"] = serde_json::json!(true);
        let r = parse_usage(&v, "ChatGPT");
        assert_eq!(r.status, Status::RateLimited);
    }

    #[test]
    fn legacy_percent_left_supported() {
        let v = serde_json::json!({
            "rate_limit": {
                "primary_window": { "percent_left": 60, "reset_after_seconds": 600 }
            }
        });
        let r = parse_usage(&v, "ChatGPT");
        assert!((r.windows[0].used_fraction - 0.40).abs() < 1e-9); // 100 - 60
    }

    #[test]
    fn overage_limit_survives_the_window_pass() {
        // C1 regression: `overage_limit_reached` sets RateLimited, then the
        // window-derived pass merges Active on top of it. The old private
        // `worst()` (`rank(a) <= rank(b)`) returned the *less* severe side and
        // silently discarded the overage signal.
        let mut v = sample();
        v["rate_limit"]["credits"] = serde_json::json!({
            "has_credits": true, "balance": "$12.00", "overage_limit_reached": true
        });
        let r = parse_usage(&v, "ChatGPT");
        assert_eq!(r.status, Status::RateLimited);
    }

    #[test]
    fn parse_money_keeps_the_sign() {
        assert_eq!(parse_money("$4.20"), Some(4.20));
        assert_eq!(parse_money("-$4.20"), Some(-4.20));
        assert_eq!(parse_money("-$0.00"), Some(0.0));
        assert_eq!(parse_money("1,024.5"), Some(1024.5));
        assert_eq!(parse_money(""), None);
        assert_eq!(parse_money("-"), None);
        assert_eq!(parse_money("null"), None);
    }

    #[test]
    fn credits_balance_parsed_when_present() {
        let v = serde_json::json!({
            "rate_limit": {
                "primary_window": { "used_percent": 10 },
                "credits": { "has_credits": true, "balance": "$4.20" }
            }
        });
        let r = parse_usage(&v, "ChatGPT");
        let b = r.balance.expect("expected a balance");
        assert!((b.total - 4.20).abs() < 1e-9);
        assert_eq!(b.symbol, "USD");
    }
}
