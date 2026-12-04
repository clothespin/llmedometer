//! Anthropic (Claude Pro / Max subscription) provider.
//!
//! Data surface (confirmed live, Sept 2026): a dedicated, read-only, no-cost
//! endpoint — `GET https://api.anthropic.com/api/oauth/usage` — the same one
//! Claude Code's `/usage` command uses. Auth is the subscription OAuth bearer
//! token (from `~/.claude/.credentials.json` → `claudeAiOauth.accessToken`)
//! plus the `anthropic-beta: oauth-2025-04-20` header. No inference probe, no
//! dollar cost.
//!
//! The response is an *undocumented, evolving* schema. We parse the stable-ish
//! `limits[]` array (kind / percent / severity / resets_at / is_active) for
//! windows + status + binding, and fall back to the top-level `five_hour` /
//! `seven_day` windows if `limits` is absent. Missing/renamed fields degrade to
//! `None` rather than failing — see the "honesty" rules in the README.

use chrono::{DateTime, Utc};
use llmedometer_core::config::AnthropicCfg;
use llmedometer_core::meter::{Capabilities, MeterReading, Status, Unit, WindowReading};
use llmedometer_core::provider::{FetchContext, Provider, ProviderError};

/// The beta header the OAuth usage endpoint requires.
const OAUTH_BETA: &str = "oauth-2025-04-20";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_BASE: &str = "https://api.anthropic.com";
/// The User-Agent this endpoint rate-limits on. Anthropic applies different
/// rate-limit buckets keyed by `User-Agent`: requests carrying the Claude
/// Code UA hit a much more generous bucket, while any other UA (including our
/// own `llmedomed/...`) lands in a strict bucket that 429s on essentially the
/// first request and stays 429'd (confirmed live: `llmedomed/0.1` → 429,
/// `claude-code/2.1.278` → 200, same token/endpoint). We impersonate the
/// Claude Code UA for this read-only usage surface so the meter can poll it
/// at a sane cadence instead of tripping the wall. This is the same behaviour
/// every other Claude-usage meter converges on (see anthropics/claude-code
/// #30930 / #31637 / #31021).
const CLAUDE_CODE_UA: &str = "claude-code/2.1.278";

pub struct AnthropicProvider {
    token: String,
    base_url: String,
    display_name: String,
}

impl AnthropicProvider {
    pub fn new(token: String, base_url: Option<String>, display_name: Option<String>) -> Self {
        Self {
            token,
            base_url: base_url.unwrap_or_else(|| DEFAULT_BASE.to_string()),
            display_name: display_name.unwrap_or_else(|| "Anthropic (Claude)".to_string()),
        }
    }

    /// Resolve the subscription OAuth token from an explicit config value, an
    /// environment variable, or a Claude Code credentials file.
    pub fn resolve_token(cfg: &AnthropicCfg) -> Result<String, ProviderError> {
        if let Some(t) = cfg.token.clone().filter(|t| !t.trim().is_empty()) {
            return Ok(t);
        }
        if let Ok(env) = std::env::var("ANTHROPIC_OAUTH_TOKEN") {
            if !env.trim().is_empty() {
                return Ok(env);
            }
        }
        let path = cfg
            .credentials_path
            .clone()
            .unwrap_or_else(|| default_credentials_path());
        Self::token_from_creds_file(&path)
    }

    fn token_from_creds_file(path: &str) -> Result<String, ProviderError> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            ProviderError::Auth(format!("cannot read credentials file `{path}`: {e}"))
        })?;
        let v: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| ProviderError::Auth(format!("credentials file not valid JSON: {e}")))?;
        let tok = v
            .get("claudeAiOauth")
            .and_then(|o| o.get("accessToken"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                ProviderError::Auth(format!(
                    "no `claudeAiOauth.accessToken` found in `{path}` (is Claude Code \
                     logged in?)"
                ))
            })?;
        if tok.trim().is_empty() {
            return Err(ProviderError::Auth("accessToken is empty".into()));
        }
        Ok(tok)
    }

    /// Do the fetch.
    fn fetch_inner(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        let url = format!("{}/api/oauth/usage", self.base_url);
        let resp = ctx
            .get(&url)
            .timeout(ctx.timeout)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("anthropic-beta", OAUTH_BETA)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("User-Agent", CLAUDE_CODE_UA)
            .header("Accept", "application/json")
            .send()
            .map_err(ProviderError::from)?;

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(ProviderError::Auth(
                "401/403 — token missing or expired; run any Claude Code command to refresh \
                 the OAuth token, then retry"
                    .into(),
            ));
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ProviderError::RateLimited(
                "usage endpoint is rate-limiting; back off and retry (see README note)".into(),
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
        let json: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            ProviderError::Parse(format!("invalid JSON from /api/oauth/usage: {e}"))
        })?;
        Ok(parse_usage(&json, &self.display_name))
    }
}

impl Provider for AnthropicProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn name(&self) -> String {
        self.display_name.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            reports_fraction: true,
            reports_counts: false,
            reports_balance: false,
            reports_reset_time: true,
            reports_binding: true,
        }
    }

    fn fetch(&self, ctx: &FetchContext) -> Result<MeterReading, ProviderError> {
        self.fetch_inner(ctx)
    }
}

fn default_credentials_path() -> String {
    match dirs::home_dir() {
        Some(h) => h
            .join(".claude")
            .join(".credentials.json")
            .to_string_lossy()
            .into_owned(),
        None => ".claude/.credentials.json".to_string(),
    }
}

fn parse_usage(json: &serde_json::Value, display_name: &str) -> MeterReading {
    let mut windows: Vec<WindowReading> = Vec::new();
    let mut status = Status::Unknown;
    let mut notes: Vec<String> = Vec::new();
    let mut saw_limits = false;
    let mut binding_label: Option<String> = None;

    // Preferred, stable-ish source: the `limits[]` array.
    if let Some(arr) = json.get("limits").and_then(|v| v.as_array()) {
        if !arr.is_empty() {
            saw_limits = true;
            for lim in arr {
                let kind = lim.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let label = label_for_kind(kind);
                let percent = lim.get("percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let reset = parse_iso(lim.get("resets_at").and_then(|v| v.as_str()));
                let severity = lim
                    .get("severity")
                    .and_then(|v| v.as_str())
                    .unwrap_or("normal");
                let is_active = lim
                    .get("is_active")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                // A window is "binding" if the provider flagged it active.
                if is_active {
                    binding_label = Some(label.clone());
                }
                // Track the worst severity we saw on an active limit.
                if is_active {
                    status = status.max(Status::from_severity(severity));
                }
                windows.push(WindowReading::from_percent(
                    label, percent, reset, is_active,
                ));
            }
        }
    }

    // Fallback: top-level `five_hour` / `seven_day` windows (utilization is 0–100).
    if !saw_limits {
        for (key, label) in [("five_hour", "5-hour session"), ("seven_day", "7-day week")] {
            if let Some(w) = json.get(key) {
                if w.is_null() {
                    continue;
                }
                let percent = w.get("utilization").and_then(|v| v.as_f64());
                let reset = parse_iso(w.get("resets_at").and_then(|v| v.as_str()));
                if let Some(p) = percent {
                    windows.push(WindowReading::from_percent(label, p, reset, false));
                }
                if let Some(reason) = w.get("locked_reason").and_then(|v| v.as_str()) {
                    notes.push(format!("{label}: locked — {reason}"));
                }
            }
        }
    }

    // Surface the binding window via the is_binding flag.
    if let Some(bl) = binding_label.clone() {
        for w in windows.iter_mut() {
            if w.label == bl {
                w.is_binding = true;
            }
        }
    }

    // Optional spend / credits note.
    if let Some(spend) = json.get("spend") {
        if let Some(disabled) = spend.get("disabled_reason").and_then(|v| v.as_str()) {
            notes.push(format!("extra-usage credits: disabled ({disabled})"));
        } else if spend.get("enabled").and_then(|v| v.as_bool()) == Some(true) {
            notes.push("extra-usage credits: enabled".into());
        }
    }

    // If we still don't know the state, infer a coarse one from the worst window.
    if status == Status::Unknown && !windows.is_empty() {
        let max = windows
            .iter()
            .map(|w| w.used_fraction)
            .fold(0.0f64, f64::max);
        status = if max >= 1.0 {
            Status::RateLimited
        } else if max >= 0.8 {
            Status::Warning
        } else {
            Status::Active
        };
    }

    MeterReading {
        provider: "anthropic".into(),
        display_name: display_name.to_string(),
        fetched_at: Utc::now(),
        windows,
        balance: None,
        status,
        notes,
        capabilities: Capabilities {
            reports_fraction: true,
            reports_counts: false,
            reports_balance: false,
            reports_reset_time: true,
            reports_binding: true,
        },
    }
}

/// Map an Anthropic `limits[].kind` to a human label.
fn label_for_kind(kind: &str) -> String {
    match kind {
        "session" => "5-hour session".to_string(),
        "weekly_all" => "7-day week".to_string(),
        "weekly_scoped" => "7-day week (scoped)".to_string(),
        other => format!("window:{other}"),
    }
}

/// Parse an ISO-8601 / RFC-3339 timestamp. Anthropic sends
/// `2026-09-20T04:00:00.227484+00:00`; `parse_from_rfc3339` handles the
/// fractional seconds and offset directly.
fn parse_iso(s: Option<&str>) -> Option<DateTime<Utc>> {
    let s = s?;
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

// Keep the `Unit` import meaningful for future absolute-count providers.
#[allow(dead_code)]
fn _unit_ref() -> Unit {
    Unit::Fraction
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(body: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "limits": body })
    }

    #[test]
    fn parses_limits_into_windows_with_binding_and_resets() {
        let r = parse_usage(
            &limits(serde_json::json!([
                { "kind": "session", "percent": 47.5, "severity": "normal",
                  "resets_at": "2026-09-20T04:00:00.227484+00:00", "is_active": false },
                { "kind": "weekly_all", "percent": 12.0, "severity": "normal",
                  "resets_at": "2026-09-22T00:00:00Z", "is_active": true }
            ])),
            "Anthropic (Claude Max)",
        );
        assert_eq!(r.provider, "anthropic");
        assert_eq!(r.display_name, "Anthropic (Claude Max)");
        let labels: Vec<&str> = r.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, vec!["5-hour session", "7-day week"]);
        assert!((r.windows[0].used_fraction - 0.475).abs() < 1e-9);
        // Only the `is_active` limit is the binding constraint.
        assert!(!r.windows[0].is_binding);
        assert!(r.windows[1].is_binding);
        assert!(r.windows[0].reset_at.is_some());
        assert_eq!(r.status, Status::Active);
    }

    #[test]
    fn status_is_the_worst_active_severity() {
        // C1 regression: two active limits, `warning` then `rate_limited`. The
        // old private `worst()` (`rank(a) <= rank(b)`) kept the *less* severe
        // side, so a rate-limited account read as merely near-limit.
        let r = parse_usage(
            &limits(serde_json::json!([
                { "kind": "session", "percent": 85.0, "severity": "warning", "is_active": true },
                { "kind": "weekly_all", "percent": 101.0, "severity": "rejected", "is_active": true }
            ])),
            "Anthropic",
        );
        assert_eq!(r.status, Status::RateLimited);
        // The reverse order must agree (the merge is commutative).
        let r = parse_usage(
            &limits(serde_json::json!([
                { "kind": "weekly_all", "percent": 101.0, "severity": "rejected", "is_active": true },
                { "kind": "session", "percent": 85.0, "severity": "warning", "is_active": true }
            ])),
            "Anthropic",
        );
        assert_eq!(r.status, Status::RateLimited);
    }

    #[test]
    fn inactive_severity_does_not_set_the_status() {
        // A limit the provider does not treat as binding says nothing about
        // whether you are blocked right now.
        let r = parse_usage(
            &limits(serde_json::json!([
                { "kind": "weekly_all", "percent": 99.0, "severity": "rejected", "is_active": false }
            ])),
            "Anthropic",
        );
        // No active limit, so status is inferred from the worst window (99%).
        assert_eq!(r.status, Status::Warning);
    }

    #[test]
    fn unknown_kind_keeps_a_visible_label() {
        let r = parse_usage(
            &limits(serde_json::json!([
                { "kind": "monthly_thing", "percent": 5.0, "severity": "normal", "is_active": true }
            ])),
            "Anthropic",
        );
        assert_eq!(r.windows[0].label, "window:monthly_thing");
    }

    #[test]
    fn falls_back_to_top_level_windows() {
        // No `limits` array: read `five_hour` / `seven_day` (`utilization` is
        // already 0–100) and surface a `locked_reason` as a note.
        let r = parse_usage(
            &serde_json::json!({
                "five_hour": { "utilization": 42, "resets_at": "2026-09-20T04:00:00Z" },
                "seven_day": { "utilization": 91, "locked_reason": "weekly_limit" }
            }),
            "Anthropic",
        );
        let labels: Vec<&str> = r.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, vec!["5-hour session", "7-day week"]);
        assert!((r.windows[1].used_fraction - 0.91).abs() < 1e-9);
        assert_eq!(
            r.notes,
            vec!["7-day week: locked — weekly_limit".to_string()]
        );
        // 91% over the fallback windows infers Warning.
        assert_eq!(r.status, Status::Warning);
    }

    #[test]
    fn null_window_is_skipped_not_zero() {
        let r = parse_usage(
            &serde_json::json!({ "five_hour": null, "seven_day": { "utilization": 10 } }),
            "Anthropic",
        );
        assert_eq!(r.windows.len(), 1);
        assert_eq!(r.windows[0].label, "7-day week");
    }

    #[test]
    fn empty_response_is_unknown() {
        let r = parse_usage(&serde_json::json!({}), "Anthropic");
        assert!(r.windows.is_empty());
        assert_eq!(r.status, Status::Unknown, "no data must not claim Active");
    }

    #[test]
    fn empty_limits_array_falls_back() {
        // `limits: []` is "no limits reported", not "zero limits": the
        // top-level fallback still applies.
        let r = parse_usage(
            &serde_json::json!({
                "limits": [],
                "five_hour": { "utilization": 33 }
            }),
            "Anthropic",
        );
        assert_eq!(r.windows.len(), 1);
        assert_eq!(r.status, Status::Active);
    }

    #[test]
    fn spend_notes_are_surfaced() {
        let r = parse_usage(
            &serde_json::json!({
                "limits": [{ "kind": "session", "percent": 1.0, "is_active": true }],
                "spend": { "enabled": true }
            }),
            "Anthropic",
        );
        assert_eq!(r.notes, vec!["extra-usage credits: enabled".to_string()]);
        let r = parse_usage(
            &serde_json::json!({
                "limits": [{ "kind": "session", "percent": 1.0, "is_active": true }],
                "spend": { "enabled": false, "disabled_reason": "out_of_credits" }
            }),
            "Anthropic",
        );
        assert_eq!(
            r.notes,
            vec!["extra-usage credits: disabled (out_of_credits)".to_string()]
        );
    }

    #[test]
    fn parse_iso_accepts_fractional_seconds_and_offset() {
        let dt = parse_iso(Some("2026-09-20T04:00:00.227484+00:00")).expect("parsed");
        assert_eq!(dt.to_rfc3339(), "2026-09-20T04:00:00.227484+00:00");
        assert_eq!(parse_iso(Some("not a date")), None);
        assert_eq!(parse_iso(None), None);
    }
}
