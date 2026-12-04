//! # llmedometer-console
//!
//! The zero-GUI display module: renders a `MeterReading` snapshot to the
//! terminal, one-shot or as a watch loop. Pure consumer of the core model — it
//! knows nothing about any specific provider.

use chrono::{DateTime, Utc};
use llmedometer_core::meter::{MeterReading, Status};

/// Options controlling rendering.
#[derive(Debug, Clone, Copy)]
pub struct RenderOpts {
    /// Emit ANSI color (auto-disabled by caller when not a TTY).
    pub color: bool,
}

impl Default for RenderOpts {
    fn default() -> Self {
        Self {
            color: std::io::IsTerminal::is_terminal(&std::io::stdout()),
        }
    }
}

/// Render a full snapshot to a string (one block per provider).
///
/// When any subscription plan reports an upcoming limit reset, the snapshot
/// opens with a single `next reset` line — the soonest one across providers —
/// so "how long until I get more usage?" is the first thing on screen.
pub fn render(readings: &[MeterReading], opts: RenderOpts) -> String {
    let now = Utc::now();
    let mut out = String::new();
    if let Some((r, reset_at)) = next_reset(readings, now) {
        let what = match r.next_reset_at(now).map(|w| w.label.as_str()) {
            Some(label) => format!("{} \u{b7} {}", r.display_name, label),
            None => r.display_name.clone(),
        };
        push(
            &mut out,
            &style(
                opts,
                "dim",
                &format!("next reset  {what} in {}\n", human_reset(reset_at, now)),
            ),
        );
    }
    for r in readings {
        render_one(&mut out, r, opts);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// The reading whose window limit resets soonest from `now`, with that reset
/// time. Skips providers with no reported reset (a prepaid balance) and resets
/// already in the past, so the countdown never points at stale data.
fn next_reset(
    readings: &[MeterReading],
    now: DateTime<Utc>,
) -> Option<(&MeterReading, DateTime<Utc>)> {
    readings
        .iter()
        .filter_map(|r| {
            r.next_reset_at(now)
                .and_then(|w| w.reset_at.map(|t| (t, r)))
        })
        .min_by_key(|(t, _)| *t)
        .map(|(t, r)| (r, t))
}

/// Render a single-line, at-a-glance snapshot (the `--mini` mode). Each
/// provider contributes a short `abbr` + its headline number, joined by
/// spaces; providers that don't fit within `max_width` visible columns are
/// dropped from the tail. Honesty rule: a window shows `NN%`, a balance shows
/// the bare amount (`$70.00`) with a status marker — never an invented
/// percentage, since a wallet with no denominator has none.
///
/// `max_width` is a visible-column budget (ANSI codes don't count). `None` =
/// no truncation.
pub fn render_mini(
    readings: &[MeterReading],
    opts: RenderOpts,
    max_width: Option<usize>,
) -> String {
    if readings.is_empty() {
        return if opts.color {
            "\x1b[2m(no providers)\x1b[0m".to_string()
        } else {
            "(no providers)".to_string()
        };
    }

    let max = max_width.unwrap_or(usize::MAX);
    let mut out = String::new();
    let mut used = 0usize;
    for r in readings {
        let (visible, text) = mini_segment(r, opts);
        let gap = if out.is_empty() { 0 } else { 1 };
        if used + gap + visible > max {
            if out.is_empty() {
                // Single provider that alone overflows: clip it to the budget.
                out = truncate_visible(&text, max);
            }
            break;
        }
        if gap == 1 {
            out.push(' ');
        }
        out.push_str(&text);
        used += gap + visible;
    }
    out
}

/// One provider's mini segment: `abbr` + headline number + optional status
/// marker. Returns `(visible_len, rendered_text)` where `visible_len` counts
/// only human-visible columns (ANSI escape codes excluded).
fn mini_segment(r: &MeterReading, o: RenderOpts) -> (usize, String) {
    let abbr = abbr_of(&r.display_name);

    // Headline: prefer a window (percent), else a balance (bare amount).
    let (value_visible, value_text, is_percent) = if let Some(w) = r.headline_window() {
        let pct = (w.used_fraction * 100.0).round();
        let t = format!("{pct}%");
        (t.chars().count(), t, true)
    } else if let Some(b) = &r.balance {
        let t = balance_str(b.total, &b.symbol);
        (t.chars().count(), t, false)
    } else {
        (1usize, "—".to_string(), false)
    };

    // Status marker (the at-a-glance alarm). `!` for near-limit, `✗` for
    // rate-limited/offline. Active → no marker.
    let (marker, marker_visible) = match r.status {
        Status::Active => (String::new(), 0),
        Status::Warning => ("!".to_string(), 1),
        Status::RateLimited => ("✗".to_string(), 1),
        Status::Unknown => ("✗".to_string(), 1),
    };

    // Color: a percent value is colored by how full it is (over → red,
    // near → yellow, else green); a balance is colored by the provider's
    // status (an empty wallet reads red, a funded one green).
    let value_color = if is_percent {
        let v = r.headline_window().map(|w| w.used_fraction).unwrap_or(0.0);
        if v >= 1.0 {
            "red"
        } else if v >= 0.8 {
            "yellow"
        } else {
            "green"
        }
    } else {
        match r.status {
            Status::Active => "green",
            Status::Warning => "yellow",
            Status::RateLimited | Status::Unknown => "red",
        }
    };
    let marker_color = match r.status {
        Status::Active => "green",
        Status::Warning => "yellow",
        Status::RateLimited | Status::Unknown => "red",
    };

    let abbr_text = style(o, "dim", &abbr);
    let value_text = style(o, value_color, &value_text);
    let marker_text = if marker.is_empty() {
        String::new()
    } else {
        format!(" {}", style(o, marker_color, &marker))
    };

    let visible = abbr.chars().count() + 1 + value_visible + marker_visible;
    let rendered = format!("{abbr_text} {value_text}{marker_text}");
    (visible, rendered)
}

/// Abbreviate a display name to its first word, capped at 4 visible chars
/// (`Anthropic (Claude Max)` → `Anth`).
fn abbr_of(name: &str) -> String {
    let first = name.split_whitespace().next().unwrap_or(name);
    first.chars().take(4).collect()
}

/// Format a balance amount with its symbol as a prefix (`$70.00`).
fn balance_str(value: f64, symbol: &str) -> String {
    let sym = if symbol.eq_ignore_ascii_case("usd") {
        "$"
    } else {
        symbol
    };
    format!("{sym}{value:.2}")
}

/// Truncate a rendered string (which may contain ANSI codes) to `max` *visible*
/// columns, dropping from the tail and re-closing any style left open.
fn truncate_visible(s: &str, max: usize) -> String {
    let mut visible = 0usize;
    let mut out = String::new();
    for c in s.chars() {
        if c == '\x1b' {
            out.push(c); // keep ANSI sequences intact
            continue;
        }
        visible += 1;
        out.push(c);
        if visible >= max {
            break;
        }
    }
    if s.contains("\x1b[") && !s.contains("\x1b[0m") {
        out.push_str("\x1b[0m");
    }
    out
}

fn render_one(out: &mut String, r: &MeterReading, o: RenderOpts) {
    push(out, &style(o, "dim", &format!("{}\n", r.display_name)));

    if r.windows.is_empty() {
        // No windows: either a balance or a failed/unknown fetch.
        if let Some(b) = &r.balance {
            let budget = b
                .budget
                .map(|bud| format!("  of ${bud:.2} budget"))
                .unwrap_or_default();
            push(
                out,
                &style(o, "dim", &format!("  balance  ${:.2}{}\n", b.total, budget)),
            );
        } else if r.status == Status::Unknown {
            push(out, &style(o, "red", "  (no data — see status below)\n"));
        } else {
            push(out, &style(o, "dim", "  (no usage windows reported)\n"));
        }
    }

    for w in &r.windows {
        render_window(out, r, w, o);
    }

    // Notes (e.g. extra-usage credits state).
    for n in &r.notes {
        push(out, &format!("  note     {n}\n"));
    }

    // Status line.
    let (color, label) = match r.status {
        Status::Active => ("green", "active"),
        Status::Warning => ("yellow", "near limit"),
        Status::RateLimited => ("red", "rate limited"),
        Status::Unknown => ("red", "unknown/offline"),
    };
    let marker = if r.status == Status::Unknown {
        " ✗"
    } else {
        ""
    };
    push(
        out,
        &style(o, color, &format!("  status   {label}{marker}\n")),
    );
}

fn render_window(
    out: &mut String,
    r: &MeterReading,
    w: &llmedometer_core::meter::WindowReading,
    o: RenderOpts,
) {
    let pct = (w.used_fraction * 100.0).round();
    let bar = bar(pct);
    let bar_color = if w.used_fraction >= 1.0 {
        "red"
    } else if w.used_fraction >= 0.8 {
        "yellow"
    } else {
        "green"
    };
    let label = w.label.clone();
    let binding = if w.is_binding { " *" } else { "" };
    push(out, &format!("  {label:<18}"));
    push(out, &style(o, bar_color, &format!("{bar}")));
    push(out, &style(o, "dim", &format!(" {pct:3.0}%")));
    if let Some(reset) = w.reset_at {
        push(
            out,
            &style(
                o,
                "dim",
                &format!("  resets {}", human_reset(reset, Utc::now())),
            ),
        );
    }
    push(out, &style(o, "dim", binding));
    push(out, "\n");
    let _ = r;
}

/// A fixed-width ASCII progress bar, 24 cells.
fn bar(pct: f64) -> String {
    let width = 24usize;
    let filled = (pct.clamp(0.0, 100.0) / 100.0 * width as f64).round() as usize;
    let over = pct >= 100.0;
    let mut s = String::new();
    for i in 0..width {
        s.push(if i < filled { '#' } else { '.' });
    }
    if over {
        s = format!("{s}(!)");
    }
    s
}

/// "resets in 2h 14m" or "resets Fri 08:00" style human form.
fn human_reset(reset: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = reset.signed_duration_since(now);
    if delta.num_seconds() <= 0 {
        return "now".to_string();
    }
    let secs = delta.num_seconds() as i64;
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{}d {}h", days, hours)
    } else if hours > 0 {
        format!("{}h {}m", hours, mins)
    } else {
        format!("{}m", mins)
    }
}

/// Minimal ANSI styling. When `o.color` is false, returns the text unchanged.
fn style(o: RenderOpts, _color: &str, text: &str) -> String {
    if !o.color {
        return text.to_string();
    }
    let code = match _color {
        "dim" => "2",
        "red" => "31",
        "yellow" => "33",
        "green" => "32",
        _ => "0",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

fn push(out: &mut String, s: &str) {
    out.push_str(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmedometer_core::meter::{BalanceReading, Capabilities, Status, WindowReading};

    fn base(id: &str, name: &str) -> MeterReading {
        MeterReading {
            provider: id.to_string(),
            display_name: name.to_string(),
            fetched_at: chrono::Utc::now(),
            windows: vec![],
            balance: None,
            status: Status::Active,
            notes: vec![],
            capabilities: Capabilities::default(),
        }
    }

    fn windowed(id: &str, name: &str, fraction: f64, status: Status) -> MeterReading {
        let mut r = base(id, name);
        r.status = status;
        r.windows = vec![WindowReading {
            label: "7-day".to_string(),
            used_fraction: fraction,
            reset_at: None,
            unit: llmedometer_core::meter::Unit::Fraction,
            raw: Some(fraction * 100.0),
            is_binding: true,
        }];
        r
    }

    fn balanced(id: &str, name: &str, total: f64, status: Status) -> MeterReading {
        let mut r = base(id, name);
        r.status = status;
        r.balance = Some(BalanceReading {
            total,
            granted: None,
            topped_up: None,
            symbol: "USD".into(),
            budget: None,
        });
        r
    }

    fn no_color() -> RenderOpts {
        RenderOpts { color: false }
    }

    #[test]
    fn render_leads_with_next_reset_across_providers() {
        let now = chrono::Utc::now();
        let mut a = windowed("anthropic", "Anthropic (Claude Max)", 0.29, Status::Active);
        a.windows[0].reset_at = Some(now + chrono::Duration::hours(26));
        a.windows.push(WindowReading {
            label: "5-hour session".to_string(),
            used_fraction: 0.9,
            reset_at: Some(now + chrono::Duration::minutes(42) + chrono::Duration::seconds(30)),
            unit: llmedometer_core::meter::Unit::Fraction,
            raw: Some(90.0),
            is_binding: false,
        });
        let mut d = balanced("deepseek", "DeepSeek", 70.0, Status::Active);
        d.windows = vec![];
        let out = render(&[a, d], no_color());
        // The soonest reset anywhere wins, named with its provider + window.
        assert!(
            out.starts_with("next reset  Anthropic (Claude Max) \u{b7} 5-hour session in 42m"),
            "got: {out}"
        );
    }

    #[test]
    fn render_has_no_next_reset_line_when_nothing_upcoming() {
        // A balance-only provider reports no reset: no header line at all.
        let d = balanced("deepseek", "DeepSeek", 70.0, Status::Active);
        let out = render(&[d], no_color());
        assert!(!out.contains("next reset"), "got: {out}");
        assert!(out.starts_with("DeepSeek"), "got: {out}");
    }

    #[test]
    fn mini_window_shows_percent() {
        let s = render_mini(
            &[windowed(
                "anthropic",
                "Anthropic (Claude Max)",
                0.29,
                Status::Active,
            )],
            no_color(),
            None,
        );
        assert_eq!(s, "Anth 29%");
    }

    #[test]
    fn mini_balance_shows_bare_amount_not_percent() {
        let s = render_mini(
            &[balanced("deepseek", "DeepSeek", 70.0, Status::Active)],
            no_color(),
            None,
        );
        assert_eq!(s, "Deep $70.00");
    }

    #[test]
    fn mini_empty_balance_marks_out() {
        let s = render_mini(
            &[balanced("deepseek", "DeepSeek", 0.0, Status::RateLimited)],
            no_color(),
            None,
        );
        assert_eq!(s, "Deep $0.00 ✗");
    }

    #[test]
    fn mini_warning_marker() {
        let s = render_mini(
            &[windowed("anthropic", "Anthropic", 0.9, Status::Warning)],
            no_color(),
            None,
        );
        assert_eq!(s, "Anth 90% !");
    }

    #[test]
    fn mini_no_data_is_em_dash() {
        // A provider with no window and no balance is degraded → Unknown → ✗.
        let mut r = base("open_ai", "ChatGPT (OpenAI)");
        r.status = Status::Unknown;
        let s = render_mini(&[r], no_color(), None);
        assert_eq!(s, "Chat — ✗");
    }

    #[test]
    fn mini_truncates_tail_to_width() {
        let a = windowed("anthropic", "Anthropic (Claude Max)", 0.29, Status::Active);
        let b = balanced("deepseek", "DeepSeek", 70.0, Status::Active);
        // "Anth 29%" is 8 visible cols; adding " Deep $70.00" (13) would be
        // 21 > 15, so only the first provider survives.
        let s = render_mini(&[a, b], no_color(), Some(15));
        assert_eq!(s, "Anth 29%");
    }

    #[test]
    fn mini_joins_multiple_providers() {
        let a = windowed("anthropic", "Anthropic (Claude Max)", 0.29, Status::Active);
        let b = balanced("deepseek", "DeepSeek", 70.0, Status::Active);
        let s = render_mini(&[a, b], no_color(), None);
        assert_eq!(s, "Anth 29% Deep $70.00");
    }

    #[test]
    fn mini_empty_snapshot() {
        let s = render_mini(&[], no_color(), None);
        assert_eq!(s, "(no providers)");
    }

    #[test]
    fn mini_colorized_keeps_ansi_balanced() {
        let s = render_mini(
            &[windowed("anthropic", "Anthropic", 0.29, Status::Active)],
            RenderOpts { color: true },
            None,
        );
        // Every style open must be closed.
        assert!(s.ends_with("\x1b[0m"));
        assert_eq!(s.matches("\x1b[2m").count(), 1); // dim abbr
    }
}
