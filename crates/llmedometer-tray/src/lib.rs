//! # llmedometer-tray
//!
//! System-tray gauge display module: one small on-screen gauge per configured
//! provider, showing how much of the available capacity is consumed.
//!
//! **MVP status:** this crate currently provides the pure *gauge math* (fraction
//! → arc geometry + status color) and a `Tooltip` builder — both testable with no
//! GUI. The actual `tray`-crate wiring (icon creation, menu, event loop) is
//! feature-gated behind `tray` and is the next milestone. Splitting the math out
//! first lets us unit-test the exact pixels we'd draw without a display.

use llmedometer_core::meter::{MeterReading, Status};

/// A 32×32 RGBA tray icon.
pub type RgbaIcon = [u8; 32 * 32 * 4];

/// Status → gauge color (RGB, 0–255).
pub fn status_rgb(status: Status) -> (u8, u8, u8) {
    match status {
        Status::Active => (74, 222, 128),     // green
        Status::Warning => (255, 196, 0),     // amber
        Status::RateLimited => (255, 71, 87), // red
        Status::Unknown => (148, 163, 184),   // slate
    }
}

/// The headline consumption fraction (0.0–1.0+) a gauge should draw, taken from
/// the provider-flagged binding window, else the largest window. `None` when the
/// provider reports no fraction (e.g. a balance-only provider) — the gauge then
/// renders a "balance" glyph, not a fake percentage.
pub fn gauge_fraction(r: &MeterReading) -> Option<f64> {
    r.headline_window().map(|w| w.used_fraction)
}

/// Draw a donut/gauge arc into a 32×32 icon: a filled ring up to `fraction` of a
/// full circle, starting at 12 o'clock, colored by `status`.
///
/// Pure function → trivially testable. This is exactly what the tray module will
/// upload as the tray icon.
pub fn render_gauge(fraction: f64, status: Status) -> RgbaIcon {
    let mut px = [0u8; 32 * 32 * 4];
    let (r, g, b) = status_rgb(status);
    let cx = 15.5_f32;
    let cy = 15.5_f32;
    let outer = 15.0_f32;
    let inner = 9.0_f32;

    // Fill fraction of the full circle.
    let frac = fraction.clamp(0.0, 1.0) as f32;
    let target = frac * std::f32::consts::TAU;

    let mut any_filled = false;
    for y in 0..32 {
        for x in 0..32 {
            let dx = (x as f32) - cx;
            let dy = (y as f32) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist > inner && dist <= outer {
                // Angle measured clockwise from 12 o'clock.
                let mut ang = (-dy).atan2(dx).to_radians();
                if ang < 0.0 {
                    ang += std::f32::consts::TAU;
                }
                if ang <= target {
                    any_filled = true;
                    let i = (y * 32 + x) * 4;
                    px[i] = r;
                    px[i + 1] = g;
                    px[i + 2] = b;
                    px[i + 3] = 255;
                }
            }
        }
    }
    // If essentially nothing is used, still show a faint ring so the icon isn't blank.
    if !any_filled {
        let (r, g, b) = (60, 70, 90);
        for y in 0..32 {
            for x in 0..32 {
                let dx = (x as f32) - cx;
                let dy = (y as f32) - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist > inner && dist <= outer {
                    let i = (y * 32 + x) * 4;
                    px[i] = r;
                    px[i + 1] = g;
                    px[i + 2] = b;
                    px[i + 3] = 255;
                }
            }
        }
    }
    px
}

/// Build the tray tooltip text for a provider's latest reading.
pub fn tooltip(r: &MeterReading) -> String {
    let mut s = format!("{}\n", r.display_name);
    for w in &r.windows {
        let pct = (w.used_fraction * 100.0).round();
        let mark = if w.is_binding { " *" } else { "" };
        s.push_str(&format!("  {}  {}%{}\n", w.label, pct, mark));
    }
    if let Some(b) = &r.balance {
        s.push_str(&format!("  balance  ${:.2}\n", b.total));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use llmedometer_core::meter::{Capabilities, WindowReading};

    fn reading(frac: f64, binding: bool) -> MeterReading {
        MeterReading {
            provider: "test".into(),
            display_name: "Test".into(),
            fetched_at: chrono::Utc::now(),
            windows: vec![WindowReading::from_percent("5-hour session", frac * 100.0, None, binding)],
            balance: None,
            status: Status::Active,
            notes: vec![],
            capabilities: Capabilities::default(),
        }
    }

    #[test]
    fn gauge_fraction_prefers_binding() {
        let mut r = reading(0.3, false);
        r.windows.push(WindowReading::from_percent("7-day week", 70.0, None, true));
        assert!((gauge_fraction(&r).unwrap() - 0.7).abs() < 1e-9);
    }

    #[test]
    fn gauge_fraction_none_for_balance_only() {
        let r = MeterReading {
            provider: "test".into(),
            display_name: "Test".into(),
            fetched_at: chrono::Utc::now(),
            windows: vec![],
            balance: Some(llmedometer_core::meter::BalanceReading {
                total: 14.0,
                granted: None,
                topped_up: None,
                symbol: "USD".into(),
                budget: None,
            }),
            status: Status::Active,
            notes: vec![],
            capabilities: Capabilities::default(),
        };
        assert!(gauge_fraction(&r).is_none());
    }

    #[test]
    fn render_gauge_produces_nonempty_ring() {
        let px = render_gauge(0.25, Status::Active);
        // A 25% arc should set some colored pixels.
        let colored = px
            .chunks(4)
            .filter(|c| c[3] == 255 && (c[0] as u16 + c[1] as u16 + c[2] as u16) > 0)
            .count();
        assert!(colored > 100, "expected a visible arc, got {colored} px");
    }
}
