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
pub fn render(readings: &[MeterReading], opts: RenderOpts) -> String {
    let mut out = String::new();
    for r in readings {
        render_one(&mut out, r, opts);
        out.push('\n');
    }
    out.trim_end().to_string()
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
                &style(
                    o,
                    "dim",
                    &format!("  balance  ${:.2}{}\n", b.total, budget),
                ),
            );
        } else if r.status == Status::Unknown {
            push(
                out,
                &style(o, "red", "  (no data — see status below)\n"),
            );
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
    let marker = if r.status == Status::Unknown { " ✗" } else { "" };
    push(
        out,
        &style(o, color, &format!("  status   {label}{marker}\n")),
    );
}

fn render_window(out: &mut String, r: &MeterReading, w: &llmedometer_core::meter::WindowReading, o: RenderOpts) {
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
    push(
        out,
        &style(
            o,
            "dim",
            &format!(" {pct:3.0}%"),
        ),
    );
    if let Some(reset) = w.reset_at {
        push(
            out,
            &style(o, "dim", &format!("  resets {}", human_reset(reset, Utc::now()))),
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
