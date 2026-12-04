//! `llmedomed --waybar` — the waybar status-bar module, in-process.
//!
//! Reads the shared state file (written by `llmedomed --watch`) and prints
//! one line of waybar JSON. Pure consumer: makes zero provider API calls of
//! its own. The on-click handler in the waybar config triggers a background
//! `llmedomed --once` to force a fresh fetch; this mode just re-renders what
//! is on disk, which waybar re-runs on its `interval`.
//!
//! Hide logic: the section collapses when the daemon's `active` set
//! (socket-level, harness-agnostic activity) is empty — no traffic to a
//! tracked provider's endpoint within `active_window_secs`. A purely local
//! desktop reads as hidden.
//!
//! The bar renders the provider being used *right now* (the first id in the
//! daemon's `active` set). A provider with several usage windows — e.g.
//! Anthropic's 5-hour session, 7-day week, and scoped (Fable) week — shows
//! one compact labelled segment per window, so all limits are visible at a
//! glance:
//!
//!     S|███░░ 45%  W|█░░░░ 13%  F|██░░░ 20%
//!
//! A single-window provider keeps the plain bar (no tag), and a balance
//! provider shows the bare amount. Honesty: only values the provider actually
//! reported are rendered; missing fields degrade to an omitted segment or "—".
//!
//! Output shape (one JSON object on stdout):
//!   { "text": "...", "tooltip": "...", "class": ["llmedomed", <status>] }
//! With `hide-empty-text` in the waybar config, an empty `text` collapses the
//! module (and the sibling image module hides via `.empty` once icon.png is
//! removed).
//!
//! Env overrides (same names the old Python scripts used):
//!   LLMEDOMED_STATE_FILE  — path to latest.json
//!                           (default $XDG_CACHE_HOME/llmedomed/latest.json)
//!   LLMEDOMED_WAYBAR_BAR  — plain bar width in cells (default 8)
//!   LLMEDOMED_WAYBAR_SEG  — per-segment bar width for multi-window providers
//!                           (default 5)

use crate::state_load::{provider_by_id, read_state, HeadlineView, ProviderView, StateView};

/// The hourglass glyph marking the next-limit-reset countdown on the bar.
/// One cell, so the segment stays narrow enough for a status bar.
pub const HOURGLASS: &str = "\u{231b}";

/// Width of the plain (single-window) bar in cells.
pub fn bar_width() -> usize {
    env_int("LLMEDOMED_WAYBAR_BAR", 8)
}

/// Width of each labelled segment for multi-window providers. Shorter than
/// `bar_width()` so several windows stay compact on the bar.
pub fn seg_width() -> usize {
    env_int("LLMEDOMED_WAYBAR_SEG", 5)
}

/// Compact mode: render tags + percentages only, no block-bar glyphs. Used on
/// narrow outputs where the full gauge would overflow the bar (e.g. a rotated
/// 1080px-wide monitor). Set `LLMEDOMED_WAYBAR_COMPACT=1` to enable.
pub fn compact() -> bool {
    matches!(
        std::env::var("LLMEDOMED_WAYBAR_COMPACT")
            .ok()
            .as_deref()
            .unwrap_or(""),
        "1" | "true" | "yes" | "on"
    )
}

fn env_int(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(default)
        .max(2)
}

/// A compact filled/unfilled bar for a 0..=1 used fraction.
pub fn bar(fraction: f64, width: usize) -> String {
    let frac = fraction.clamp(0.0, 1.0);
    let filled = (width as f64 * frac).round() as usize;
    "█".repeat(filled) + &"░".repeat(width.saturating_sub(filled))
}

/// A short, stable tag for a usage window.
///
/// Anthropic windows map to the Claude Code abbreviations: session → S,
/// week → W, scoped (Fable) → F. Other providers fall back to a leading-letter
/// tag. Tags are only used to disambiguate several windows of one provider.
pub fn window_tag(label: &str) -> String {
    let l = label.to_lowercase();
    if l.contains("session") {
        return "S".to_string();
    }
    if l.contains("scoped") {
        return "F".to_string();
    }
    if l.contains("week") {
        return "W".to_string();
    }
    if l.contains("primary") {
        return "P".to_string();
    }
    if l.contains("secondary") {
        return "S".to_string();
    }
    for tok in label.replace(['-', '/', '(', ')'], " ").split_whitespace() {
        let alpha: String = tok.chars().filter(|c| c.is_alphabetic()).collect();
        if !alpha.is_empty() {
            return alpha.chars().next().unwrap().to_uppercase().to_string();
        }
    }
    "?".to_string()
}

/// Compact, labelled segments for a provider's windows.
///
/// A single window renders as a plain bar (no tag); several windows render as
/// `<TAG>|<bar> <PCT>%` segments so each limit is visible at a glance. Only
/// values the provider reported are shown; a window without a value is omitted.
pub fn windows_text(windows: &[crate::state_load::WindowView], seg_width: usize) -> String {
    let wins: Vec<&crate::state_load::WindowView> =
        windows.iter().filter(|w| w.fraction().is_some()).collect();
    if wins.is_empty() {
        return String::new();
    }
    if wins.len() == 1 {
        let val = wins[0].fraction().unwrap();
        return format!("{} {}%", bar(val, bar_width()), pct(val));
    }
    let mut tags: Vec<String> = Vec::new();
    let mut segs: Vec<String> = Vec::new();
    for w in wins {
        let val = w.fraction().unwrap();
        let base = window_tag(&w.label);
        let mut tag = base.clone();
        let mut n = 2;
        while tags.contains(&tag) {
            tag = format!("{base}{n}");
            n += 1;
        }
        tags.push(tag.clone());
        segs.push(format!("{}|{} {}%", tag, bar(val, seg_width), pct(val)));
    }
    segs.join("  ")
}

/// `45` for a 0..=1 used fraction (rounded half away from zero, matching the
/// old `int(round(...))`).
pub fn pct(v: f64) -> String {
    format!("{}", (v * 100.0).round() as i64)
}

/// Compact form: `<TAG> <PCT>%` per window (no block-bar glyphs), joined by
/// two spaces. A single window renders bare `<PCT>%`. Used on narrow outputs
/// where the full gauge would overflow the bar.
pub fn windows_text_compact(windows: &[crate::state_load::WindowView]) -> String {
    let wins: Vec<&crate::state_load::WindowView> =
        windows.iter().filter(|w| w.fraction().is_some()).collect();
    if wins.is_empty() {
        return String::new();
    }
    if wins.len() == 1 {
        return format!("{}%", pct(wins[0].fraction().unwrap()));
    }
    let mut tags: Vec<String> = Vec::new();
    let mut segs: Vec<String> = Vec::new();
    for w in wins {
        let val = w.fraction().unwrap();
        let base = window_tag(&w.label);
        let mut tag = base.clone();
        let mut n = 2;
        while tags.contains(&tag) {
            tag = format!("{base}{n}");
            n += 1;
        }
        tags.push(tag.clone());
        segs.push(format!("{tag} {}%", pct(val)));
    }
    segs.join("  ")
}

/// `HH:MM` reset readout from an RFC3339 `reset_at`; `""` when the
/// field is absent or unparseable. The date is dropped for bar width.
pub fn human_reset(reset_at: Option<&str>) -> String {
    let Some(ts) = reset_at else {
        return String::new();
    };
    let ts = ts.replace('T', " ");
    let ts = ts.trim_end_matches('Z');
    if let Some(idx) = ts.find(' ') {
        return ts[idx + 1..].chars().take(5).collect();
    }
    ts.to_string()
}

/// Whole seconds since the epoch for an RFC3339 timestamp, `None` when the
/// daemon's `reset_at` is missing or unparseable.
fn epoch_secs(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.timestamp())
}

/// The bar's next-reset countdown: `⌛ 4h 27m`, or `⌛ 27m` under an hour.
///
/// Deliberately the most compact form of the reading, because the bar has no
/// room for a clock time or a window label: one glyph plus hours and minutes.
/// `""` when the provider reports no *upcoming* reset — a prepaid balance
/// never resets, and a reset already in the past is stale data, not a
/// countdown — so the caller omits the segment entirely rather than showing a
/// zero.
pub fn next_reset_text(reset_at: Option<&str>, now: i64) -> String {
    let Some(at) = reset_at.and_then(epoch_secs) else {
        return String::new();
    };
    let secs = at - now;
    if secs <= 0 {
        return String::new();
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    if h > 0 {
        format!("{HOURGLASS} {h}h {m}m")
    } else {
        format!("{HOURGLASS} {m}m")
    }
}

/// The current wall clock in whole seconds since the epoch (`now` for the
/// countdown), so the value tracks the reader's clock rather than the
/// daemon's last write.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One compact line for a provider (used in the tooltip).
///
/// Multi-window providers list every window with its label, used %, and reset
/// time; single-window and balance providers keep the headline readout.
pub fn provider_line(p: &ProviderView) -> String {
    let name = p.name.clone().unwrap_or_else(|| p.id.clone());
    // D7: a 429 keeps the last good reading in the store, so the tooltip says
    // how old the number is instead of presenting it as current.
    let name = if p.stale {
        match p.age_secs {
            Some(a) => format!("{name} (stale {}m)", a / 60),
            None => format!("{name} (stale)"),
        }
    } else {
        name
    };
    let wins: Vec<&crate::state_load::WindowView> = p
        .windows
        .iter()
        .filter(|w| w.fraction().is_some())
        .collect();
    if !wins.is_empty() {
        let parts: Vec<String> = wins
            .iter()
            .map(|w| {
                let val = w.fraction().unwrap();
                let reset = human_reset(w.reset_at.as_deref());
                let tail = if reset.is_empty() {
                    String::new()
                } else {
                    format!("  (resets {reset})")
                };
                format!("{}: {}%{tail}", w.label, pct(val))
            })
            .collect();
        return format!("{name}  {}", parts.join("   "));
    }
    let Some(h) = &p.headline else {
        return format!("{name}  —");
    };
    match h {
        HeadlineView::Percent {
            value, reset_at, ..
        } => {
            let tail = {
                let r = human_reset(reset_at.as_deref());
                if r.is_empty() {
                    String::new()
                } else {
                    format!("  (resets {r})")
                }
            };
            format!("{name}  {}%{tail}", pct(*value))
        }
        HeadlineView::Balance { value, symbol, .. } => {
            format!("{name}  {}{value:.2}", symbol.as_deref().unwrap_or(""))
        }
    }
}

/// The full waybar module output for the current state file: one JSON object
/// with `text`, `tooltip`, and `class`. The caller prints it.
pub fn render() -> serde_json::Value {
    let (state, _mtime) = read_state();
    // Hide the whole section only when the daemon's `active` set is present
    // and *empty* — no socket-level activity to a tracked provider within the
    // recency window. A missing key (hand-edited/legacy file) falls back to
    // showing, matching the old scripts; so does any read failure.
    let Some(state) = state else {
        return idle_or_unknown(None);
    };
    if state.has_active && state.active.is_empty() {
        return idle_or_unknown(Some(&state));
    }
    if state.providers.is_empty() {
        return unknown("no providers");
    }
    // The bar follows the provider being used *right now* — the first id in
    // the daemon's `active` set (the same one the icon blinks) — or, when the
    // key is absent from the file, the top-level headline. It shows only what
    // that provider reports: a percent bar, a balance amount, or nothing for
    // a status-only provider.
    let focus_id = if !state.has_active {
        match state.headline.clone() {
            Some(h) => h,
            None => return serde_json::json!({ "text": "", "class": ["llmedomed", "unknown"] }),
        }
    } else {
        state
            .active
            .iter()
            .filter_map(|v| v.as_str())
            .next()
            .unwrap_or("")
            .to_string()
    };
    let Some(focus) = provider_by_id(&state.providers, &focus_id) else {
        // The active provider is not in the snapshot (pruned/degraded): don't
        // render a stale bar from another provider — just the icon.
        return serde_json::json!({ "text": "", "class": ["llmedomed", "unknown"] });
    };
    let text = bar_text(focus, &state, focus_id.as_str(), now_secs());
    let tooltip = full_tooltip(&state, now_secs());
    let status = focus.status.as_deref().unwrap_or("unknown");
    serde_json::json!({
        "text": text,
        "tooltip": tooltip,
        "class": ["llmedomed", status],
    })
}

fn idle_or_unknown(state: Option<&crate::state_load::StateView>) -> serde_json::Value {
    match state {
        Some(s) if !s.providers.is_empty() => serde_json::json!({
            "text": "",
            "class": ["llmedomed", "idle"],
        }),
        Some(_) => unknown("no providers"),
        None => serde_json::json!({
            "text": "…",
            "tooltip": "llmedomed: no state file yet",
            "class": ["llmedomed", "unknown"],
        }),
    }
}

fn unknown(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "text": "…",
        "tooltip": format!("llmedomed: {msg}"),
        "class": ["llmedomed", "unknown"],
    })
}

fn bar_text(focus: &ProviderView, state: &StateView, focus_id: &str, now: i64) -> String {
    let Some(h) = &focus.headline else {
        // No numeric headline: status-only provider (or a degraded fetch). No
        // bar, no display — the blinking icon activity gauge is the whole
        // story. A provider that is *not* in the active set (e.g. the
        // headline-only render when the file has no `active` key) shows a
        // placeholder instead, so something still says something.
        let in_active =
            state.has_active && state.active.iter().any(|v| v.as_str() == Some(focus_id));
        return if in_active {
            String::new()
        } else {
            "—".to_string()
        };
    };
    match h {
        HeadlineView::Percent { .. } => {
            // The next-reset countdown rides at the tail of the bar: the hours
            // and minutes until this provider's soonest window limit resets.
            let countdown = next_reset_text(focus.next_reset_at.as_deref(), now);
            let tail = if countdown.is_empty() {
                String::new()
            } else {
                format!("  {countdown}")
            };
            if compact() {
                let c = windows_text_compact(&focus.windows);
                if !c.is_empty() {
                    return format!("{c}{tail}");
                }
            }
            let multi = windows_text(&focus.windows, seg_width());
            if multi.is_empty() {
                // No window list to render: fall back to the single headline.
                match h {
                    HeadlineView::Percent { value, .. } => {
                        format!("{} {}%{tail}", bar(*value, bar_width()), pct(*value))
                    }
                    _ => unreachable!(),
                }
            } else {
                format!("{multi}{tail}")
            }
        }
        HeadlineView::Balance { value, symbol, .. } => {
            format!("{}{value:.2}", symbol.as_deref().unwrap_or(""))
        }
    }
}

/// The tooltip: one line per provider, then the next upcoming reset, the
/// snapshot age and the degraded count.
fn full_tooltip(state: &StateView, now: i64) -> String {
    let mut t: Vec<String> = state.providers.iter().map(provider_line).collect();
    if let Some(nr) = &state.next_reset {
        let at = next_reset_text(nr.reset_at.as_deref(), now);
        if !at.is_empty() {
            let who = format!(
                "{}{}",
                nr.provider,
                nr.label
                    .as_deref()
                    .map(|l| format!(" {l}"))
                    .unwrap_or_default()
            );
            t.push(format!("{at} until {who} resets"));
        }
    }
    if let Some(gen) = &state.generated_at {
        if !gen.is_empty() {
            t.push(format!("\nupdated {gen}"));
        }
    }
    if state.degraded.unwrap_or(0) > 0 {
        t.push(format!(
            "{} provider(s) degraded",
            state.degraded.unwrap_or(0)
        ));
    }
    t.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_load::WindowView;

    fn win(label: &str, value: f64, reset_at: Option<&str>) -> WindowView {
        WindowView {
            label: label.to_string(),
            value: serde_json::json!(value),
            reset_at: reset_at.map(|s| s.to_string()),
            is_binding: true,
        }
    }

    fn view(id: &str, windows: Vec<WindowView>, next_reset_at: Option<&str>) -> ProviderView {
        ProviderView {
            id: id.to_string(),
            name: Some(id.to_string()),
            status: Some("active".to_string()),
            headline: Some(HeadlineView::Percent {
                value: 0.45,
                label: Some("week".to_string()),
                reset_at: windows.first().and_then(|w| w.reset_at.clone()),
                is_binding: true,
            }),
            windows,
            next_reset_at: next_reset_at.map(|s| s.to_string()),
            notes: vec![],
            fetched_at: None,
            age_secs: None,
            stale: false,
        }
    }

    /// `now` = 2026-09-17T12:00:00Z for a deterministic timeline.
    const NOW: i64 = 1_789_267_200;

    fn rfc(offset_secs: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp(NOW + offset_secs, 0)
            .unwrap()
            .to_rfc3339()
    }

    #[test]
    fn next_reset_text_is_hourglass_plus_hours_and_minutes() {
        assert_eq!(
            next_reset_text(Some(&rfc(4 * 3600 + 27 * 60)), NOW),
            "⌛ 4h 27m"
        );
    }

    #[test]
    fn next_reset_text_drops_hours_when_under_one() {
        assert_eq!(next_reset_text(Some(&rfc(42 * 60)), NOW), "⌛ 42m");
    }

    #[test]
    fn next_reset_text_keeps_hours_past_a_day() {
        // "hours and minutes" — the bar shows the raw hour count, not days, so
        // the segment width never changes.
        assert_eq!(
            next_reset_text(Some(&rfc(26 * 3600 + 5 * 60)), NOW),
            "⌛ 26h 5m"
        );
    }

    #[test]
    fn next_reset_text_empty_when_absent_past_or_unparseable() {
        assert_eq!(next_reset_text(None, NOW), "");
        assert_eq!(next_reset_text(Some(&rfc(-5)), NOW), "");
        assert_eq!(next_reset_text(Some("not a date"), NOW), "");
    }

    #[test]
    fn bar_appends_countdown_for_the_focused_provider() {
        let at = rfc(2 * 3600);
        let p = view(
            "anthropic",
            vec![win("5-hour session", 0.45, Some(at.as_str()))],
            Some(at.as_str()),
        );
        let state = StateView {
            generated_at: None,
            providers: vec![p.clone()],
            headline: None,
            next_reset: None,
            degraded: None,
            active: vec![],
            has_active: false,
        };
        assert_eq!(
            bar_text(&p, &state, "anthropic", NOW),
            "████░░░░ 45%  \u{231b} 2h 0m"
        );
    }

    #[test]
    fn bar_omits_countdown_when_provider_has_no_upcoming_reset() {
        // A balance-style provider with no reset time: the bar is unchanged.
        let mut p = view("deepseek", vec![], None);
        p.headline = Some(HeadlineView::Balance {
            value: 70.0,
            symbol: Some("$".to_string()),
            status: Some("active".to_string()),
        });
        let state = StateView {
            generated_at: None,
            providers: vec![p.clone()],
            headline: None,
            next_reset: None,
            degraded: None,
            active: vec![],
            has_active: false,
        };
        assert_eq!(bar_text(&p, &state, "deepseek", NOW), "$70.00");
        assert_eq!(full_tooltip(&state, NOW), "deepseek  $70.00");
    }

    #[test]
    fn tooltip_names_the_global_next_reset() {
        let state = StateView {
            generated_at: None,
            providers: vec![],
            headline: None,
            next_reset: Some(crate::state_load::NextResetView {
                provider: "anthropic".to_string(),
                label: Some("5-hour session".to_string()),
                reset_at: Some(rfc(3 * 3600 + 5 * 60)),
            }),
            degraded: None,
            active: vec![],
            has_active: false,
        };
        assert_eq!(
            full_tooltip(&state, NOW),
            "⌛ 3h 5m until anthropic 5-hour session resets"
        );
    }
}
