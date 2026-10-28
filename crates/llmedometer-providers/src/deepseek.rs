//! DeepSeek provider (prepaid balance).
//!
//! Data surface: `GET https://api.deepseek.com/user/balance` with the ordinary
//! DeepSeek API key as the Bearer credential. This is a documented, stable
//! endpoint (the docs list it under the account API). The response is:
//!
//! ```json
//! {
//!   "is_available": true,
//!   "balance_infos": [
//!     { "currency": "USD", "total_balance": "14.00",
//!       "granted_balance": "2.00", "topped_up_balance": "12.00" }
//!   ]
//! }
//! ```
//!
//! Amounts are **decimal strings**, not floats — we parse them as strings and
//! never invent a number the provider didn't send. A balance is a wallet with
//! no denominator, so this provider reports a `BalanceReading` (not a window);
//! an optional `budget_usd` in config lets the gauge render a fraction.
//! `is_available == false` maps to `RateLimited` (a 402 "insufficient balance"
//! condition).

use llmedometer_core::config::DeepSeekCfg;
use llmedometer_core::meter::{BalanceReading, Capabilities, MeterReading, Status};
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};

const DEFAULT_BASE: &str = "https://api.deepseek.com";

pub struct DeepSeekProvider {
    api_key: String,
    base_url: String,
    budget_usd: Option<f64>,
    display_name: String,
}

impl DeepSeekProvider {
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
            display_name: display_name.unwrap_or_else(|| "DeepSeek".to_string()),
        }
    }

    /// Resolve the API key from config or the `DEEPSEEK_API_KEY` env var.
    pub fn resolve_key(cfg: &DeepSeekCfg) -> Result<String, ProviderError> {
        cfg.api_key
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                std::env::var("DEEPSEEK_API_KEY")
                    .ok()
                    .filter(|t| !t.trim().is_empty())
            })
            .ok_or_else(|| {
                ProviderError::Auth(
                    "no DeepSeek API key found — set `api_key` in config or the \
                     DEEPSEEK_API_KEY env var"
                        .into(),
                )
            })
    }

    /// The single URL this provider reads. Named here so the API guard, the
    /// tests, and `--doctor` all speak about the same endpoint instead of each
    /// rebuilding the string and hoping they agree.
    pub fn metering_url(&self) -> String {
        format!("{}/user/balance", self.base_url)
    }

    fn fetch_inner(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        let url = self.metering_url();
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
                "401/403 — DeepSeek API key is missing or invalid".into(),
            ));
        }
        if status == reqwest::StatusCode::PAYMENT_REQUIRED {
            // 402 "Insufficient Balance" — the wallet is empty.
            return Ok(parse_balance(
                &serde_json::Value::Object(Default::default()),
                false,
                self,
            ));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::RateLimited(
                "DeepSeek balance endpoint is rate-limiting; back off and retry".into(),
            ));
        }
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                detail: truncate(&body, 200),
            });
        }

        let body: String = resp.text().map_err(ProviderError::from)?;
        let json: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| ProviderError::Parse(format!("invalid JSON from /user/balance: {e}")))?;
        let available = json
            .get("is_available")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        Ok(parse_balance(&json, available, self))
    }
}

impl Provider for DeepSeekProvider {
    fn id(&self) -> &'static str {
        "deepseek"
    }

    fn name(&self) -> String {
        self.display_name.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            reports_fraction: false,
            reports_counts: false,
            reports_balance: true,
            reports_reset_time: false,
            reports_binding: false,
        }
    }

    fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        self.fetch_inner(ctx)
    }
}

fn parse_balance(
    json: &serde_json::Value,
    available: bool,
    prov: &DeepSeekProvider,
) -> MeterReading {
    let mut notes: Vec<String> = Vec::new();
    if !available {
        notes
            .push("balance unavailable for new API calls (top up on platform.deepseek.com)".into());
    }

    // Prefer a USD entry; fall back to the first one if only CNY (etc.) is present.
    let infos = json.get("balance_infos").and_then(|v| v.as_array());
    let mut balance: Option<BalanceReading> = None;
    if let Some(arr) = infos {
        let usd = arr
            .iter()
            .find(|b| b.get("currency").and_then(|c| c.as_str()) == Some("USD"));
        let chosen = usd.or_else(|| arr.first());
        if let Some(b) = chosen {
            if let Some(total) = parse_decimal(b.get("total_balance")) {
                let currency = b
                    .get("currency")
                    .and_then(|v| v.as_str())
                    .unwrap_or("USD")
                    .to_string();
                balance = Some(BalanceReading {
                    total,
                    granted: parse_decimal(b.get("granted_balance")),
                    topped_up: parse_decimal(b.get("topped_up_balance")),
                    symbol: currency,
                    budget: prov.budget_usd,
                });
            }
        }
    }

    let status = if available {
        Status::Active
    } else {
        Status::RateLimited
    };

    MeterReading {
        provider: "deepseek".into(),
        display_name: prov.display_name.clone(),
        fetched_at: chrono::Utc::now(),
        windows: vec![],
        balance,
        status,
        notes,
        capabilities: Capabilities {
            reports_fraction: false,
            reports_counts: false,
            reports_balance: true,
            reports_reset_time: false,
            reports_binding: false,
        },
    }
}

/// Parse a decimal amount string (`"14.00"`) to f64; `None` when absent/malformed.
fn parse_decimal(v: Option<&serde_json::Value>) -> Option<f64> {
    v.and_then(|x| x.as_str())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .or_else(|| v.and_then(|x| x.as_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov() -> DeepSeekProvider {
        DeepSeekProvider::new("sk-test".into(), None, Some(100.0), None)
    }

    #[test]
    fn parses_usd_balance_preferring_usd() {
        let v = serde_json::json!({
            "is_available": true,
            "balance_infos": [
                { "currency": "CNY", "total_balance": "500.00", "granted_balance": "100.00", "topped_up_balance": "400.00" },
                { "currency": "USD", "total_balance": "70.00", "granted_balance": "10.00", "topped_up_balance": "60.00" }
            ]
        });
        let r = parse_balance(&v, true, &prov());
        let b = r.balance.expect("expected balance");
        assert_eq!(b.symbol, "USD");
        assert!((b.total - 70.0).abs() < 1e-9);
        assert!((b.granted.unwrap() - 10.0).abs() < 1e-9);
        assert!((b.topped_up.unwrap() - 60.0).abs() < 1e-9);
        // Budget carried through for a gauge fraction.
        assert!((b.budget.unwrap() - 100.0).abs() < 1e-9);
        assert_eq!(r.status, Status::Active);
    }

    #[test]
    fn unavailable_maps_to_ratelimited() {
        let v = serde_json::json!({ "is_available": false, "balance_infos": [] });
        let r = parse_balance(&v, false, &prov());
        assert_eq!(r.status, Status::RateLimited);
        assert!(r.balance.is_none());
        assert!(!r.notes.is_empty());
    }

    #[test]
    fn no_usd_falls_back_to_first() {
        let v = serde_json::json!({
            "is_available": true,
            "balance_infos": [ { "currency": "CNY", "total_balance": "500.00" } ]
        });
        let r = parse_balance(&v, true, &prov());
        let b = r.balance.expect("expected balance");
        assert_eq!(b.symbol, "CNY");
        assert!((b.total - 500.0).abs() < 1e-9);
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
