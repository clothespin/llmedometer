//! The shared state file — the canonical, on-disk snapshot every lightweight
//! reader consumes (the `--serve` dashboard, status-bar scripts). The watch
//! loop writes it once per fetch cycle and whenever the socket-activity set
//! changes; readers are pure consumers and make zero API calls of their own,
//! so a bar that refreshes every few seconds never hammers a provider.
//!
//! Written atomically (temp file in the same dir + rename) so a reader that
//! happens to open it mid-write always sees either the old file or the new
//! one, never a truncated byte sequence.
//!
//! Default path: `$XDG_CACHE_HOME/llmedomed/latest.json` (i.e.
//! `~/.cache/llmedomed/latest.json`). Override with the `LLMEDOMED_STATE_FILE`
//! environment variable or the `--state-file` CLI flag.

use std::path::PathBuf;

use serde::Serialize;

use crate::meter::{BalanceReading, MeterReading, Status, WindowReading};

/// One provider in the on-disk snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct StateProvider {
    /// Stable provider id (`anthropic`, `openai`, `deepseek`, `openrouter`).
    pub id: String,
    /// Human name (`Anthropic (Claude Max)`).
    pub name: String,
    /// `active` | `warning` | `rate_limited` | `unknown`.
    pub status: &'static str,
    /// The single number this provider leads with, if any.
    pub headline: Option<Headline>,
    /// Full windows, for richer renderers (the `--serve` dashboard).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowState>,
    /// Balance, when the provider reports one (DeepSeek).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<BalanceReading>,
    /// When this provider's soonest window limit resets (RFC3339), if it
    /// reports one that is still in the future. Kept beside the windows so a
    /// reader does not have to re-derive "soonest future reset" itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_reset_at: Option<String>,
    /// Free-form provider notes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// When this reading was fetched (RFC3339).
    pub fetched_at: String,
    /// How old this reading was when the snapshot was built, in whole seconds.
    /// A reader needs no clock of its own to notice a provider that has not
    /// refreshed.
    pub age_secs: i64,
    /// `age_secs` exceeded [`STALE_AFTER_SECS`]: the number on screen is not
    /// current (typically a 429 keeping the last good reading alive), so a
    /// renderer should dim it rather than present it as live.
    pub stale: bool,
}

/// The age at which a stored reading is considered stale (D7). Comfortably
/// above the default 30 s refresh, so a normal cycle never trips it, but
/// short enough that a provider stuck on 429 is visibly flagged.
pub const STALE_AFTER_SECS: i64 = 120;

/// The one number to lead with for a provider: a used-fraction window
/// (Anthropic's binding window, or the largest), or a balance (DeepSeek).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Headline {
    /// A used-fraction window. `value` is 0.0..=1.0 (may exceed 1.0 if over).
    Percent {
        value: f64,
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reset_at: Option<String>,
        is_binding: bool,
    },
    /// A monetary / credit balance. `status` is carried here (unlike the
    /// `Percent` variant, whose `value` already encodes severity) so a
    /// single-number consumer can color a wallet readout — a `$0.00` is
    /// "out", a `$70.00` is "fine" — without back-referencing the provider.
    Balance {
        value: f64,
        symbol: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        budget: Option<f64>,
        status: &'static str,
    },
}

/// A single window in the on-disk snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct WindowState {
    pub label: String,
    pub value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    pub is_binding: bool,
}

/// The next upcoming limit reset across every provider on this machine — the
/// one answer to "how long until I get more usage?" for subscription plans.
///
/// `reset_at` is RFC3339, so a reader with its own clock (the dashboard, a
/// status bar) renders a live countdown from it rather than a snapshot string
/// that goes stale between writes.
#[derive(Debug, Clone, Serialize)]
pub struct NextReset {
    /// The provider id the reset belongs to (`anthropic`, `openai`, …).
    pub provider: String,
    /// The window label that resets (`"5-hour session"`).
    pub label: String,
    /// When that window's limit resets (RFC3339).
    pub reset_at: String,
}

/// The whole on-disk snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct StateFile {
    /// When this snapshot was written (RFC3339).
    pub generated_at: String,
    /// All providers currently enabled, sorted by id.
    pub providers: Vec<StateProvider>,
    /// The provider a glance should land on: the worst status first, then the
    /// highest headline. `None` when there are no providers.
    pub headline: Option<String>,
    /// Count of providers whose latest reading is `unknown` (fetch failed).
    pub degraded: usize,
    /// Provider ids with socket-level activity inside `active_window_secs`
    /// of `generated_at` — something on this machine was talking to that
    /// provider's endpoint just now (see `crate::active`). Ordered by
    /// most-recent activity, so `active[0]` is the provider in use right now.
    pub active: Vec<String>,
    /// The recency window (seconds) behind `active`.
    pub active_window_secs: f64,
    /// The soonest limit reset across all providers, `None` when no provider
    /// reported a future reset (prepaid-only setups, or a degraded snapshot).
    /// Subscription plans only: a balance has no reset to count down to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_reset: Option<NextReset>,
}

/// Map a `Status` onto the string form stored in the state file.
pub fn status_str(s: Status) -> &'static str {
    match s {
        Status::Active => "active",
        Status::Warning => "warning",
        Status::RateLimited => "rate_limited",
        Status::Unknown => "unknown",
    }
}

/// Build a `StateFile` from the latest readings. Pure — no I/O.
pub fn build(readings: &[MeterReading], active: &[String], active_window_secs: f64) -> StateFile {
    // One clock reading for the whole snapshot, so "upcoming" means the same
    // instant for every provider and the top-level pick is consistent.
    let now = chrono::Utc::now();
    let mut providers: Vec<StateProvider> = readings
        .iter()
        .map(|r| StateProvider {
            id: r.provider.clone(),
            name: r.display_name.clone(),
            status: status_str(r.status),
            headline: headline_of(r),
            windows: r
                .windows
                .iter()
                .map(|w| WindowState {
                    label: w.label.clone(),
                    value: w.used_fraction,
                    reset_at: w.reset_at.map(|d| d.to_rfc3339()),
                    is_binding: w.is_binding,
                })
                .collect(),
            balance: r.balance.clone(),
            next_reset_at: r
                .next_reset_at(now)
                .and_then(|w| w.reset_at)
                .map(|d| d.to_rfc3339()),
            notes: r.notes.clone(),
            fetched_at: r.fetched_at.to_rfc3339(),
            age_secs: (now - r.fetched_at).num_seconds().max(0),
            stale: (now - r.fetched_at).num_seconds() >= STALE_AFTER_SECS,
        })
        .collect();
    providers.sort_by(|a, b| a.id.cmp(&b.id));

    let degraded = providers.iter().filter(|p| p.status == "unknown").count();

    // Top-level headline: the worst status first (unknown > rate_limited >
    // warning > active), tie-broken by highest headline value.
    let rank = |s: &str| match s {
        "unknown" => 0,
        "rate_limited" => 1,
        "warning" => 2,
        _ => 3,
    };
    let headline = providers
        .iter()
        .max_by(|a, b| {
            let (ra, rb) = (rank(a.status), rank(b.status));
            rb.cmp(&ra)
                .then_with(|| a.headline_value().total_cmp(&b.headline_value()))
        })
        .map(|p| p.id.clone());

    // Preserve the caller's order: `active` is already ordered by
    // most-recent socket activity, and `active[0]` must stay the provider in
    // use right now.
    let mut seen: std::collections::BTreeSet<&String> = std::collections::BTreeSet::new();
    let active: Vec<String> = active
        .iter()
        .filter(|id| seen.insert(id))
        .cloned()
        .collect();

    StateFile {
        generated_at: now.to_rfc3339(),
        providers,
        headline,
        degraded,
        active,
        active_window_secs,
        next_reset: next_reset_of(readings, now),
    }
}

/// The soonest future window reset across all readings, with its provider and
/// window label — the global "next reset" a glance-anchored display leads with.
/// `None` when no provider reports an upcoming reset.
fn next_reset_of(
    readings: &[MeterReading],
    now: chrono::DateTime<chrono::Utc>,
) -> Option<NextReset> {
    readings
        .iter()
        .filter_map(|r| {
            r.next_reset_at(now)
                .and_then(|w| w.reset_at.map(|t| (t, r, w.label.clone())))
        })
        .min_by_key(|(t, _, _)| *t)
        .map(|(t, r, label)| NextReset {
            provider: r.provider.clone(),
            label,
            reset_at: t.to_rfc3339(),
        })
}

impl StateProvider {
    /// The numeric value of the provider's headline, for ranking.
    ///
    /// A used-fraction window (`0.0..=1.0`) and a dollar balance are not the
    /// same unit, so a raw `$12` used to out-rank a 99% window. Only comparable
    /// things are compared: a balance divides by its configured budget (the
    /// same fraction a gauge would draw), and a balance with no denominator —
    /// which has no fraction at all, by the honesty rule — ranks below every
    /// window rather than above one. A provider with no number ranks last.
    fn headline_value(&self) -> f64 {
        match &self.headline {
            Some(Headline::Percent { value, .. }) => *value,
            Some(Headline::Balance {
                value,
                budget: Some(b),
                ..
            }) if *b > 0.0 => *value / *b,
            Some(Headline::Balance { .. }) => -1.0,
            None => f64::MIN,
        }
    }
}

/// The one number to lead with: prefer the provider-flagged binding window,
/// else the largest window, else a balance.
fn headline_of(r: &MeterReading) -> Option<Headline> {
    if let Some(w) = r.headline_window() {
        return Some(window_headline(w));
    }
    if let Some(b) = &r.balance {
        return Some(Headline::Balance {
            value: b.total,
            symbol: b.symbol.clone(),
            budget: b.budget,
            status: status_str(r.status),
        });
    }
    None
}

fn window_headline(w: &WindowReading) -> Headline {
    Headline::Percent {
        value: w.used_fraction,
        label: w.label.clone(),
        reset_at: w.reset_at.map(|d| d.to_rfc3339()),
        is_binding: w.is_binding,
    }
}

/// Resolve the state-file path: `LLMEDOMED_STATE_FILE` if set, else the XDG
/// cache dir.
pub fn default_path() -> PathBuf {
    if let Ok(p) = std::env::var("LLMEDOMED_STATE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let cache = dirs::cache_dir().unwrap_or_else(|| PathBuf::from("."));
    cache.join("llmedomed").join("latest.json")
}

/// Serialize `readings` to a `StateFile` and write it atomically to `path`
/// (creating parent dirs). Atomic = write to a temp file in the same
/// directory, then rename over the target, so readers never see a partial
/// file.
pub fn write_atomic(
    readings: &[MeterReading],
    active: &[String],
    active_window_secs: f64,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    let state = build(readings, active, active_window_secs);
    let json = serde_json::to_string_pretty(&state)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meter::{BalanceReading, Capabilities, MeterReading, Status};

    fn reading(id: &str, status: Status) -> MeterReading {
        MeterReading {
            provider: id.to_string(),
            display_name: format!("{id} name"),
            fetched_at: chrono::Utc::now(),
            windows: vec![WindowReading {
                label: "5-hour".to_string(),
                used_fraction: 0.29,
                reset_at: Some(chrono::Utc::now() + chrono::Duration::hours(2)),
                unit: crate::meter::Unit::Fraction,
                raw: Some(29.0),
                is_binding: true,
            }],
            balance: None,
            status,
            notes: vec![],
            capabilities: Capabilities::default(),
        }
    }

    #[test]
    fn next_reset_picks_soonest_future_window() {
        let now = chrono::Utc::now();
        let mut r = reading("anthropic", Status::Active);
        r.windows = vec![
            WindowReading::from_percent(
                "7-day week",
                13.0,
                Some(now + chrono::Duration::days(6)),
                false,
            ),
            WindowReading::from_percent(
                "5-hour session",
                45.0,
                Some(now + chrono::Duration::hours(2)),
                true,
            ),
            // A reset already in the past is stale, not upcoming.
            WindowReading::from_percent(
                "stale",
                99.0,
                Some(now - chrono::Duration::minutes(5)),
                false,
            ),
        ];
        let w = r.next_reset_at(now).expect("an upcoming reset");
        assert_eq!(w.label, "5-hour session");
    }

    #[test]
    fn next_reset_none_without_a_reported_reset() {
        // A prepaid balance reports no window and no reset time: nothing to
        // count down to.
        let mut r = reading("deepseek", Status::Active);
        r.windows = vec![WindowReading::from_percent("week", 10.0, None, true)];
        assert!(r.next_reset_at(chrono::Utc::now()).is_none());
    }

    #[test]
    fn a_fresh_reading_has_zero_age_and_is_not_stale() {
        let f = build(&[reading("anthropic", Status::Active)], &[], 120.0);
        let p = &f.providers[0];
        assert!(p.age_secs <= 1, "just-fetched age was {}", p.age_secs);
        assert!(!p.stale);
    }

    #[test]
    fn an_old_reading_is_marked_stale_with_its_age() {
        // A 429 keeps the last good reading in the store; the snapshot says so.
        let mut r = reading("anthropic", Status::RateLimited);
        r.fetched_at = chrono::Utc::now() - chrono::Duration::seconds(STALE_AFTER_SECS + 60);
        let p = &build(&[r], &[], 120.0).providers[0];
        assert!(p.age_secs >= STALE_AFTER_SECS, "age {}", p.age_secs);
        assert!(p.stale);
    }

    #[test]
    fn build_publishes_next_reset_globally_and_per_provider() {
        let now = chrono::Utc::now();
        let mut a = reading("anthropic", Status::Active);
        a.windows = vec![WindowReading::from_percent(
            "5-hour session",
            45.0,
            Some(now + chrono::Duration::hours(9)),
            true,
        )];
        let mut o = reading("openai", Status::Active);
        o.windows = vec![
            WindowReading::from_percent(
                "secondary week",
                5.0,
                Some(now + chrono::Duration::days(3)),
                false,
            ),
            WindowReading::from_percent(
                "primary window",
                30.0,
                Some(now + chrono::Duration::hours(4)),
                true,
            ),
        ];
        let s = build(&[a, o], &[], 15.0);

        // Global: the soonest across every provider, with its owner + label.
        let nr = s.next_reset.clone().expect("a next reset");
        assert_eq!(nr.provider, "openai");
        assert_eq!(nr.label, "primary window");
        assert!(nr.reset_at.len() > 10);

        // Per provider: each one's own soonest, so a bar can count down for
        // the provider it is displaying.
        let by = |id: &str| {
            s.providers
                .iter()
                .find(|p| p.id == id)
                .unwrap()
                .next_reset_at
                .clone()
        };
        assert!(by("anthropic").is_some());
        assert!(by("openai").is_some());
    }

    #[test]
    fn next_reset_absent_when_nothing_upcoming() {
        let now = chrono::Utc::now();
        let mut r = reading("anthropic", Status::Active);
        r.windows = vec![WindowReading::from_percent(
            "5-hour session",
            45.0,
            Some(now - chrono::Duration::hours(1)),
            true,
        )];
        let s = build(&[r], &[], 15.0);
        assert!(s.next_reset.is_none());
        assert!(s.providers[0].next_reset_at.is_none());
        let raw = serde_json::to_string(&s).unwrap();
        // `skip_serializing_if` keeps the schema unchanged for balance-only setups.
        assert!(!raw.contains("\"next_reset\""));
        assert!(!raw.contains("\"next_reset_at\""));
    }

    #[test]
    fn build_picks_binding_window_as_headline() {
        let s = build(&[reading("anthropic", Status::Active)], &[], 15.0);
        assert_eq!(s.providers.len(), 1);
        match s.providers[0].headline.as_ref().unwrap() {
            Headline::Percent {
                value, is_binding, ..
            } => {
                assert!((value - 0.29).abs() < 1e-9);
                assert!(*is_binding);
            }
            _ => panic!("expected a percent headline"),
        }
        assert_eq!(s.headline.as_deref(), Some("anthropic"));
        assert_eq!(s.degraded, 0);
    }

    #[test]
    fn degraded_counts_unknown() {
        let s = build(
            &[
                reading("anthropic", Status::Active),
                reading("openai", Status::Unknown),
            ],
            &[],
            15.0,
        );
        assert_eq!(s.degraded, 1);
        // Unknown outranks active for the top-level headline.
        assert_eq!(s.headline.as_deref(), Some("openai"));
    }

    #[test]
    fn balance_headline_carries_status() {
        let mut r = reading("deepseek", Status::RateLimited);
        r.windows.clear();
        r.balance = Some(BalanceReading {
            total: 0.0,
            granted: None,
            topped_up: None,
            symbol: "USD".into(),
            budget: None,
        });
        let s = build(&[r], &[], 15.0);
        match s.providers[0].headline.as_ref().unwrap() {
            Headline::Balance {
                value,
                symbol,
                status,
                ..
            } => {
                assert!((value - 0.0).abs() < 1e-9);
                assert_eq!(symbol, "USD");
                assert_eq!(status, &"rate_limited");
            }
            _ => panic!("expected a balance headline"),
        }
    }

    fn windowed(id: &str, fraction: f64) -> MeterReading {
        let mut r = reading(id, Status::Active);
        r.windows[0].used_fraction = fraction;
        r
    }

    fn wallet(id: &str, total: f64, budget: Option<f64>) -> MeterReading {
        let mut r = reading(id, Status::Active);
        r.windows.clear();
        r.balance = Some(BalanceReading {
            total,
            granted: None,
            topped_up: None,
            symbol: "USD".into(),
            budget,
        });
        r
    }

    #[test]
    fn a_dollar_balance_does_not_outrank_a_filled_window() {
        // C10: `headline_value()` used to return the raw amount for a balance,
        // so $12 beat a 99% window in the tie-break within one status rank.
        let s = build(
            &[
                windowed("anthropic", 0.99),
                wallet("openrouter", 12.0, None),
            ],
            &[],
            15.0,
        );
        assert_eq!(s.headline.as_deref(), Some("anthropic"));
    }

    #[test]
    fn a_budgeted_balance_ranks_by_its_fraction() {
        // $12 of a $50 budget is 0.24 — under a 0.29 window, over a 0.10 one.
        let s = build(
            &[
                windowed("anthropic", 0.29),
                wallet("openrouter", 12.0, Some(50.0)),
            ],
            &[],
            15.0,
        );
        assert_eq!(s.headline.as_deref(), Some("anthropic"));
        let s = build(
            &[
                windowed("anthropic", 0.10),
                wallet("openrouter", 12.0, Some(50.0)),
            ],
            &[],
            15.0,
        );
        assert_eq!(s.headline.as_deref(), Some("openrouter"));
    }

    #[test]
    fn a_provider_with_no_number_ranks_last() {
        let mut empty = reading("deepseek", Status::Active);
        empty.windows.clear();
        let s = build(&[empty, windowed("anthropic", 0.0)], &[], 15.0);
        assert_eq!(s.headline.as_deref(), Some("anthropic"));
    }

    #[test]
    fn status_still_outranks_the_headline_value() {
        // The value is only a tie-break *within* one status rank: a Warning
        // provider wins over a numerically larger Active one.
        let mut warning = wallet("openrouter", 12.0, Some(50.0));
        warning.status = Status::Warning;
        let s = build(&[windowed("anthropic", 0.99), warning], &[], 15.0);
        assert_eq!(s.headline.as_deref(), Some("openrouter"));
    }

    #[test]
    fn active_is_deduped_and_keeps_recency_order() {
        let s = build(
            &[],
            &["openrouter".into(), "anthropic".into(), "openrouter".into()],
            15.0,
        );
        // Order is the caller's (most-recent activity first), not alphabetical.
        assert_eq!(s.active, vec!["openrouter", "anthropic"]);
        assert!((s.active_window_secs - 15.0).abs() < 1e-9);
    }

    #[test]
    fn write_atomic_roundtrips() {
        let dir =
            std::env::temp_dir().join(format!("llmedo_statefile_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("latest.json");
        write_atomic(
            &[reading("anthropic", Status::Active)],
            &["anthropic".to_string()],
            15.0,
            &path,
        )
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["providers"].as_array().unwrap().len(), 1);
        assert!(parsed["generated_at"].as_str().is_some());
        assert_eq!(parsed["active"][0].as_str(), Some("anthropic"));
        assert_eq!(parsed["active_window_secs"].as_f64(), Some(15.0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
