//! "Active" detection: which providers have recent *metered* usage.
//!
//! The web dashboard (M5, `llmedomed --serve`) animates the bars of providers
//! that are "active" right now. "Active" here means the same thing as the
//! waybar hide/show rule from M4: a **tracked metered** endpoint has logged
//! usage within a recent window. Local / unmapped endpoints — `local-router`,
//! `lmstudio`, `custom`, `127.0.0.1` origins, or an empty provider — never
//! count, so a purely-local session reads as "nothing active."
//!
//! This module is **pure** logic over a flat list of activity rows. It makes
//! no I/O and no network calls: the caller (`llmedomed --serve`) reads the
//! rows from the Hermes state DB (`~/.hermes/state.db`, table
//! `session_model_usage`) and hands them in. Keeping the rule pure keeps it
//! unit-testable headless and shares one definition of "active" with the
//! dashboard.
//!
//! The provider ids returned match the dashboard's `StateProvider.id` values
//! (`anthropic`, `openai`, `deepseek`, `openrouter`) — the same stable ids the
//! watcher writes into `latest.json`.

/// A single activity row, as read from `session_model_usage`.
#[derive(Debug, Clone)]
pub struct ActivityRow {
    /// `billing_provider` column (may be empty).
    pub billing_provider: String,
    /// `billing_base_url` column (may be empty).
    pub billing_base_url: String,
    /// `last_seen` column: Unix epoch seconds (float).
    pub last_seen: f64,
}

/// Map a `(billing_provider, base_url)` pair to the dashboard's stable
/// provider id, or `None` when it is a local / unmapped endpoint that must not
/// count as metered activity. This is the single source of truth for both the
/// "is this metered?" question and the id the dashboard keys on.
///
/// Mirrors M4's `_map_provider`: a row is metered when the provider name is a
/// known billing provider *or* the base URL names a known metered host.
pub fn provider_id_for(billing_provider: &str, billing_base_url: &str) -> Option<&'static str> {
    let bp = billing_provider.trim().to_ascii_lowercase();
    let bu = billing_base_url.to_ascii_lowercase();
    if bp == "anthropic" || bu.contains("anthropic.com") {
        return Some("anthropic");
    }
    if bp == "openai"
        || bp == "openai-codex"
        || bu.contains("chatgpt.com")
        || bu.contains("openai.com")
    {
        return Some("openai");
    }
    if bp == "deepseek" || bu.contains("deepseek.com") {
        return Some("deepseek");
    }
    if bp == "openrouter" || bu.contains("openrouter.ai") {
        return Some("openrouter");
    }
    None
}

/// `true` when the pair refers to a tracked metered endpoint (i.e.
/// `provider_id_for` resolves to some id).
pub fn is_metered(billing_provider: &str, billing_base_url: &str) -> bool {
    provider_id_for(billing_provider, billing_base_url).is_some()
}

/// Which provider ids are "active": metered activity within `hide_after`
/// seconds of `now`. Pure — no I/O. Returns a sorted, de-duplicated set.
///
/// `hide_after` defaults are the caller's concern; the dashboard uses the same
/// 120 s window as M4 so "active in the bar" and "active in the dashboard"
/// agree.
pub fn active_ids(rows: &[ActivityRow], now: f64, hide_after: f64) -> std::collections::BTreeSet<&'static str> {
    let mut out = std::collections::BTreeSet::new();
    for r in rows {
        if let Some(id) = provider_id_for(&r.billing_provider, &r.billing_base_url) {
            if (now - r.last_seen) <= hide_after {
                out.insert(id);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(bp: &str, bu: &str, last_seen: f64) -> ActivityRow {
        ActivityRow {
            billing_provider: bp.into(),
            billing_base_url: bu.into(),
            last_seen,
        }
    }

    #[test]
    fn maps_metered_providers_to_ids() {
        assert_eq!(provider_id_for("anthropic", "https://api.anthropic.com"), Some("anthropic"));
        assert_eq!(provider_id_for("openai", "https://chatgpt.com/backend-api/codex/"), Some("openai"));
        assert_eq!(provider_id_for("openai-codex", "https://chatgpt.com/backend-api/codex"), Some("openai"));
        assert_eq!(provider_id_for("deepseek", "https://api.deepseek.com/v1/"), Some("deepseek"));
        assert_eq!(provider_id_for("openrouter", "https://openrouter.ai/api/v1/"), Some("openrouter"));
    }

    #[test]
    fn excludes_local_and_unmapped() {
        assert_eq!(provider_id_for("custom", "http://127.0.0.1:8080/v1"), None);
        assert_eq!(provider_id_for("local-router", "http://127.0.0.1:8080/v1"), None);
        assert_eq!(provider_id_for("lmstudio", "http://127.0.0.1:1234/v1"), None);
        assert_eq!(provider_id_for("", ""), None);
    }

    #[test]
    fn is_metered_follows_id() {
        assert!(is_metered("deepseek", "https://api.deepseek.com/v1"));
        assert!(!is_metered("custom", "http://127.0.0.1:8080/v1"));
    }

    #[test]
    fn active_only_within_window() {
        let now = 1_000_000.0;
        let rows = vec![
            row("anthropic", "https://api.anthropic.com", now - 5.0),   // fresh
            row("deepseek", "https://api.deepseek.com/v1", now - 500.0), // stale
            row("custom", "http://127.0.0.1:8080/v1", now - 1.0),         // local: never
        ];
        let active = active_ids(&rows, now, 120.0);
        assert!(active.contains(&"anthropic"));
        assert!(!active.contains(&"deepseek"));
        assert_eq!(active.len(), 1);
    }

    #[test]
    fn de_dups_and_sorts() {
        let now = 1_000_000.0;
        let rows = vec![
            row("anthropic", "https://api.anthropic.com", now - 1.0),
            row("anthropic", "https://api.anthropic.com", now - 2.0),
            row("openrouter", "https://openrouter.ai/api/v1/", now - 3.0),
        ];
        let active = active_ids(&rows, now, 120.0);
        let v: Vec<&str> = active.iter().map(|s| *s).collect();
        assert_eq!(v, vec!["anthropic", "openrouter"]);
    }
}
