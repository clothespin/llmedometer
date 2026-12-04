//! Read-side of the shared state file.
//!
//! The watch daemon (`--watch`) is the only writer of
//! `~/.cache/llmedomed/latest.json`; the waybar bar (`--waybar`), the
//! activity-light poller (`--rate`), and the mako alert oneshot (`--alert`)
//! are pure readers. They deserialize the daemon's snapshot here and make no
//! provider API calls of their own, so a bar that refreshes every few seconds
//! never hammers a provider.
//!
//! The shapes mirror the daemon-side serializers in
//! [`llmedometer_core::statefile`] (same JSON, opposite direction). The
//! deserialization is lenient: unknown fields are ignored and a corrupt or
//! missing file degrades to `None` at the call sites rather than erroring,
//! matching the read-failure fallbacks the old Python scripts used.

use std::path::PathBuf;

use anyhow::Context;
use serde::Deserialize;

/// A single usage window as published in the state file.
#[derive(Debug, Clone, Deserialize)]
pub struct WindowView {
    pub label: String,
    #[serde(default)]
    pub value: serde_json::Value,
    #[serde(default)]
    pub reset_at: Option<String>,
    #[serde(default)]
    pub is_binding: bool,
}

impl WindowView {
    /// The window's used fraction (0.0–1.0), or `None` when the provider
    /// did not report a numeric value for this window.
    pub fn fraction(&self) -> Option<f64> {
        self.value.as_f64()
    }
}

/// The one number a provider leads with, if any.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeadlineView {
    Percent {
        value: f64,
        #[serde(default)]
        #[allow(dead_code)]
        label: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        reset_at: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        is_binding: bool,
    },
    Balance {
        value: f64,
        #[serde(default)]
        symbol: Option<String>,
        #[serde(default)]
        #[allow(dead_code)]
        status: Option<String>,
    },
}

/// One provider in the on-disk snapshot.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderView {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub headline: Option<HeadlineView>,
    #[serde(default)]
    pub windows: Vec<WindowView>,
    /// When this provider's soonest window resets (RFC3339), when it reports
    /// one that is still in the future.
    #[serde(default)]
    pub next_reset_at: Option<String>,
    /// Free-form provider notes.
    #[serde(default)]
    #[allow(dead_code)]
    pub notes: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub fetched_at: Option<String>,
    /// Seconds since the reading was fetched, as recorded by the writer (D7).
    #[serde(default)]
    pub age_secs: Option<i64>,
    /// The writer marked this reading older than `STALE_AFTER_SECS` (a 429
    /// keeping the last good value alive), so renderers dim it.
    #[serde(default)]
    pub stale: bool,
}

/// The next upcoming limit reset across all providers, as published by the
/// daemon (`statefile::NextReset`).
#[derive(Debug, Clone, Deserialize)]
pub struct NextResetView {
    pub provider: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub reset_at: Option<String>,
}

/// The whole on-disk snapshot, as read.
#[derive(Debug, Clone, Deserialize)]
pub struct StateView {
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub providers: Vec<ProviderView>,
    #[serde(default)]
    pub headline: Option<String>,
    /// The soonest limit reset of any provider, when one is upcoming.
    #[serde(default)]
    pub next_reset: Option<NextResetView>,
    #[serde(default)]
    pub degraded: Option<i64>,
    #[serde(default)]
    pub active: Vec<serde_json::Value>,
    /// Whether the `active` key was present in the JSON at all. A missing
    /// key is not the same as an empty set: the old scripts treated an absent
    /// key as "show" (defensive) while an empty list hides the section.
    /// The daemon always writes the key, so this only matters for hand-edited
    /// or legacy state files.
    #[serde(default)]
    pub has_active: bool,
}

/// The provider entry with this id, or `None` when absent.
pub fn provider_by_id<'a>(providers: &'a [ProviderView], id: &str) -> Option<&'a ProviderView> {
    providers.iter().find(|p| p.id == id)
}

/// Resolve the state-file path: `LLMEDOMED_STATE_FILE` if set, else
/// `$XDG_CACHE_HOME/llmedomed/latest.json`, else `~/.cache/llmedomed/latest.json`.
pub fn state_path() -> PathBuf {
    if let Ok(p) = std::env::var("LLMEDOMED_STATE_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let cache = match std::env::var("XDG_CACHE_HOME") {
        Ok(c) if !c.trim().is_empty() => PathBuf::from(c),
        _ => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".cache"),
    };
    cache.join("llmedomed").join("latest.json")
}

/// Read the daemon state file. Returns `(state, mtime)` on success, or
/// `(None, 0)` when the file is missing or unparseable. Call sites fall back
/// gracefully to their no-state render.
pub fn read_state() -> (Option<StateView>, i64) {
    match read_state_path(&state_path()) {
        Ok((s, mtime)) => (Some(s), mtime),
        Err(_) => (None, 0),
    }
}

/// Read the daemon state file at an explicit path (for tests).
pub fn read_state_path(path: &std::path::Path) -> anyhow::Result<(StateView, i64)> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading state file {}", path.display()))?;
    let mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        })
        .unwrap_or(0);
    // Peek at the raw object first so a *missing* `active` key can be told
    // apart from an empty one (the old scripts treated the two differently).
    let mut v: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing state file {}", path.display()))?;
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "has_active".to_string(),
            serde_json::json!(obj.contains_key("active")),
        );
    }
    let state: StateView = serde_json::from_value(v)
        .with_context(|| format!("decoding state file {}", path.display()))?;
    Ok((state, mtime))
}
