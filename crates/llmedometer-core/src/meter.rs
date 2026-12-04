//! The meter data model.
//!
//! The whole point of llmedometer is honesty about units. Subscription LLM
//! plans rarely quote a fixed token ceiling, so we capture whatever a provider
//! actually reports and express it in one of three shapes:
//!
//! * **window fraction** — `used_fraction` over a rolling window + reset time
//!   (Anthropic's 5h / 7d windows),
//! * **remaining count** — absolute `limit`/`remaining` in a unit (a metered
//!   API), or
//! * **balance** — a monetary/credit balance that *is* the limit (DeepSeek).
//!
//! A display module renders only what is present and never invents a number the
//! provider didn't send.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Coarse health of a provider's capacity right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// Under limit, no warnings.
    Active,
    /// Near limit / early-warning threshold crossed.
    Warning,
    /// Currently rejected or over the limit.
    RateLimited,
    /// We couldn't determine the state (fetch failed, field missing).
    Unknown,
}

impl Status {
    /// Map a provider's `severity` string (Anthropic uses `normal`, etc.) onto
    /// our enum. Unknown severities degrade to `Active` rather than failing.
    pub fn from_severity(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "normal" | "active" | "allowed" => Self::Active,
            "warning" | "allowed_warning" | "near_limit" => Self::Warning,
            "rejected" | "rate_limited" | "rate_limit" | "over" | "exceeded" => Self::RateLimited,
            _ => Self::Active,
        }
    }

    /// Severity order: `Active` < `Warning` < `RateLimited` < `Unknown`.
    fn rank(self) -> u8 {
        match self {
            Status::Active => 0,
            Status::Warning => 1,
            Status::RateLimited => 2,
            Status::Unknown => 3,
        }
    }

    /// The more severe of two statuses — the merge a provider needs when one
    /// response carries several limits and the reading must report the worst.
    ///
    /// Each provider used to own a private `worst()` that compared `rank(a) <=
    /// rank(b)` and so returned the *less* severe side; only the `Unknown`
    /// seed hid it. The severity of a multi-window response is a product
    /// invariant, so it lives here once rather than in two copies.
    ///
    /// `Unknown` means "no information", not "worse than rate-limited", so it
    /// is the identity element: a scan that starts at `Unknown` and then sees
    /// `Active` reports `Active`, and only a scan that saw nothing at all
    /// stays `Unknown`. (The state file's top-level *attention* ranking sorts
    /// `unknown` first for a different reason — a degraded provider deserves
    /// the glance — which is why that ordering lives in `statefile::build`
    /// rather than here.)
    pub fn max(self, other: Self) -> Self {
        match (self, other) {
            (Status::Unknown, s) | (s, Status::Unknown) => s,
            (a, b) => {
                if a.rank() >= b.rank() {
                    a
                } else {
                    b
                }
            }
        }
    }
}

/// What a provider actually measures. Honesty about units is the point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unit {
    /// Pure window fraction, no absolute unit (Anthropic utilization).
    Fraction,
    /// Absolute tokens.
    Tokens,
    /// Absolute requests.
    Requests,
    /// Monetary / credit balance.
    Balance,
}

/// One rolling-window reading.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowReading {
    /// Human label, e.g. "5-hour session", "7-day week".
    pub label: String,
    /// Normalized to `0.0..=1.0` (may exceed 1.0 if over the limit).
    pub used_fraction: f64,
    /// When this window resets, if the provider says so.
    pub reset_at: Option<DateTime<Utc>>,
    /// The unit this window is expressed in.
    pub unit: Unit,
    /// The raw provider value, kept for transparency (e.g. Anthropic reports
    /// `utilization` as a percent, 0–100).
    pub raw: Option<f64>,
    /// True when this is the binding constraint the provider flagged.
    pub is_binding: bool,
}

impl WindowReading {
    /// `percent` is the provider's 0–100 figure (e.g. Anthropic `utilization`).
    pub fn from_percent(
        label: impl Into<String>,
        percent: f64,
        reset_at: Option<DateTime<Utc>>,
        is_binding: bool,
    ) -> Self {
        Self {
            label: label.into(),
            used_fraction: percent / 100.0,
            reset_at,
            unit: Unit::Fraction,
            raw: Some(percent),
            is_binding,
        }
    }

    /// Build a window from absolute `used`/`limit` amounts (e.g. OpenRouter
    /// credit limits, ChatGPT key limits). `used_fraction` is `used / limit`
    /// (may exceed 1.0 when over the limit); `raw` keeps the absolute `used`
    /// amount for transparency.
    pub fn from_limit(
        label: impl Into<String>,
        used: f64,
        limit: f64,
        reset_at: Option<DateTime<Utc>>,
        is_binding: bool,
    ) -> Self {
        let fraction = if limit > 0.0 { used / limit } else { 0.0 };
        Self {
            label: label.into(),
            used_fraction: fraction,
            reset_at,
            unit: Unit::Balance,
            raw: Some(used),
            is_binding,
        }
    }
}

/// A monetary / credit balance that *is* the limit (no window, no reset).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BalanceReading {
    pub total: f64,
    /// Split out by the provider when available (e.g. DeepSeek granted vs top-up).
    pub granted: Option<f64>,
    pub topped_up: Option<f64>,
    /// ISO-4217 code or symbol, e.g. "USD".
    pub symbol: String,
    /// Optional user-configured denominator so a gauge can show a fraction.
    pub budget: Option<f64>,
}

/// What this provider can report. Lets displays render only what exists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub reports_fraction: bool,
    pub reports_counts: bool,
    pub reports_balance: bool,
    pub reports_reset_time: bool,
    pub reports_binding: bool,
}

/// The single unit of output from any provider: "here's where you are now."
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeterReading {
    /// Stable provider id (matches `Provider::id`).
    pub provider: String,
    /// Human name (e.g. "Anthropic (Claude Max)").
    pub display_name: String,
    /// When we fetched this.
    pub fetched_at: DateTime<Utc>,
    /// One or more windows (Anthropic: 5h + 7d). Empty for balance-only.
    pub windows: Vec<WindowReading>,
    /// Present when the provider reports a balance (DeepSeek).
    pub balance: Option<BalanceReading>,
    pub status: Status,
    /// Free-form provider notes ("overage disabled: out_of_credits", ...).
    pub notes: Vec<String>,
    /// What this provider can report (copied from `Provider::capabilities`).
    pub capabilities: Capabilities,
}

impl MeterReading {
    /// The subscription window whose limit resets soonest from `now` — the one
    /// a "resets in 4h 27m" countdown should track.
    ///
    /// Only a reset the provider actually reported, and that is still in the
    /// future, counts: a prepaid balance (DeepSeek, OpenRouter credits) has no
    /// window and therefore no reset, and a reset already in the past is not
    /// "upcoming" (it is stale data, not a countdown). Returns `None` when this
    /// provider has no future reset to show.
    pub fn next_reset_at(&self, now: DateTime<Utc>) -> Option<&WindowReading> {
        self.windows
            .iter()
            .filter_map(|w| w.reset_at.map(|t| (t, w)))
            .filter(|(t, _)| *t > now)
            .min_by_key(|(t, _)| *t)
            .map(|(_, w)| w)
    }

    /// The most-consumed window, if any — the number a gauge should lead with.
    pub fn headline_window(&self) -> Option<&WindowReading> {
        // Prefer the provider-flagged binding window, else the largest.
        self.windows.iter().find(|w| w.is_binding).or_else(|| {
            self.windows
                .iter()
                .max_by(|a, b| a.used_fraction.total_cmp(&b.used_fraction))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Status;

    #[test]
    fn from_severity_maps_provider_strings() {
        assert_eq!(Status::from_severity("normal"), Status::Active);
        assert_eq!(Status::from_severity("allowed_warning"), Status::Warning);
        assert_eq!(Status::from_severity("REJECTED"), Status::RateLimited);
        // An unrecognized severity degrades to Active, never Unknown.
        assert_eq!(Status::from_severity("brand_new_verb"), Status::Active);
    }

    #[test]
    fn max_returns_the_more_severe_side() {
        // The bug this replaces (`rank(a) <= rank(b)`) returned the *lower*
        // rank, so `max(RateLimited, Active)` came back Active and a
        // rate-limited window was reported as healthy.
        assert_eq!(Status::RateLimited.max(Status::Active), Status::RateLimited);
        assert_eq!(Status::Active.max(Status::RateLimited), Status::RateLimited);
        assert_eq!(Status::Warning.max(Status::Active), Status::Warning);
        assert_eq!(Status::Active.max(Status::Warning), Status::Warning);
        assert_eq!(
            Status::RateLimited.max(Status::Warning),
            Status::RateLimited
        );
        assert_eq!(
            Status::Warning.max(Status::RateLimited),
            Status::RateLimited
        );
    }

    #[test]
    fn max_treats_unknown_as_no_information() {
        // A scan seeds `Unknown` and merges what the response actually says:
        // the first real severity must win, and only seeing nothing at all
        // leaves the reading `Unknown`.
        assert_eq!(Status::Unknown.max(Status::Active), Status::Active);
        assert_eq!(Status::Active.max(Status::Unknown), Status::Active);
        assert_eq!(
            Status::Unknown.max(Status::RateLimited),
            Status::RateLimited
        );
        assert_eq!(
            Status::RateLimited.max(Status::Unknown),
            Status::RateLimited
        );
        assert_eq!(Status::Unknown.max(Status::Unknown), Status::Unknown);
    }

    #[test]
    fn max_is_commutative_and_idempotent() {
        let all = [
            Status::Active,
            Status::Warning,
            Status::RateLimited,
            Status::Unknown,
        ];
        for a in all {
            assert_eq!(a.max(a), a, "{a:?} with itself");
            for b in all {
                assert_eq!(a.max(b), b.max(a), "{a:?} vs {b:?}");
            }
        }
    }
}
