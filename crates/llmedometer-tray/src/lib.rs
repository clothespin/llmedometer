//! # llmedometer-tray
//!
//! System-tray gauge display: one tray icon showing how much of the available
//! capacity is consumed.
//!
//! The tray icon is a **composite**: a status-colored vertical fill bar (fill =
//! headline window fraction) behind a static Anthropic brand mark (bundled as
//! a PNG, tinted white). The bar is dynamic (recomputed each refresh); the
//! mark is a fixed asset.
//!
//! Two layers of code:
//!
//! * **Pure pixel math** (always compiled, no GUI): `status_rgb`, `render_bar`,
//!   `composite_mark`, `render_icon`. Unit-testable headless.
//! * **`TrayRuntime`** (feature-gated on `tray`): owns the `tray_icon::TrayIcon`
//!   and pushes `set_icon`/`set_tooltip` each refresh. Backed by the `ksni`
//!   (StatusNotifierItem, D-Bus) backend, so it works on both Wayland and
//!   X11 sessions whose tray hosts SNI items. Fails soft if no tray display
//!   is available (e.g. no `org.kde.StatusNotifierWatcher` on the bus).
//!
//! The brand-mark PNG is rendered from the thesvg project
//! (https://github.com/glincker/thesvg, MIT) — see `assets/LICENCE-thesvg.txt`.

use llmedometer_core::meter::{MeterReading, Status};

/// Pixel dimensions of the tray icon.
pub const ICON_SIZE: usize = 64;

/// A 64×64 RGBA tray icon.
pub type RgbaIcon = [u8; ICON_SIZE * ICON_SIZE * 4];

/// Right-hand margin for the vertical fill bar (px).
pub const BAR_MARGIN: usize = 8;
/// Width of the vertical fill bar (px).
pub const BAR_W: usize = 16;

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

/// Load the bundled Anthropic brand-mark PNG into a square RGBA buffer.
/// Returns `None` if the asset is missing or fails to decode. The mark is
/// rasterized at its native size; compositing scales it down.
#[cfg(feature = "tray")]
pub fn load_mark(_size: usize) -> Option<(Vec<u8>, usize)> {
    // `include_bytes!` bakes the bytes into the binary, so the icon resolves
    // the same way no matter where the binary is copied. Reading
    // `env!("CARGO_MANIFEST_DIR")` embedded *this build machine's* path
    // (`/home/ian/projects/.../assets/anthropic_mark.png`), so an installed or
    // packaged binary rendered no mark at all on a machine without that tree.
    let img = image::load_from_memory(ANTHROPIC_MARK_PNG).ok()?;
    let rgba = img.to_rgba8();
    Some((rgba.to_vec(), rgba.width() as usize))
}

/// The bundled brand-mark PNG, embedded at compile time (see `load_mark`).
#[cfg(feature = "tray")]
const ANTHROPIC_MARK_PNG: &[u8] = include_bytes!("../assets/anthropic_mark.png");

/// Composite the brand mark (a square RGBA buffer) onto the bar, centered.
/// Uses standard alpha-over so the mark's transparency lets the bar show
/// through where the mark isn't opaque.
///
/// `mark_rgba` must be a square buffer (w×h). It is scaled down (nearest-neighbour)
/// to fit a target square of `mark_size`×`mark_size` centered on the gauge.
pub fn composite_mark(
    gauge: &[u8; ICON_SIZE * ICON_SIZE * 4],
    mark_rgba: &[u8],
    mark_w: usize,
    mark_size: usize,
) -> [u8; ICON_SIZE * ICON_SIZE * 4] {
    let mut out = *gauge;
    if mark_rgba.len() != mark_w * mark_w * 4 || mark_w == 0 {
        return out;
    }
    let offset = (ICON_SIZE - mark_size) / 2;
    for y in 0..mark_size {
        for x in 0..mark_size {
            // Nearest-neighbour sample from the source mark.
            let sx = (x as f32 / mark_size as f32 * mark_w as f32) as usize;
            let sy = (y as f32 / mark_size as f32 * mark_w as f32) as usize;
            let s = (sy * mark_w + sx.min(mark_w - 1)) * 4;
            let ma = mark_rgba[s + 3] as f32 / 255.0;
            if ma == 0.0 {
                continue;
            }
            let (dx, dy) = (offset + x, offset + y);
            if dx >= ICON_SIZE || dy >= ICON_SIZE {
                continue;
            }
            let d = (dy * ICON_SIZE + dx) * 4;
            // Alpha-over: mark (source) over gauge (dest).
            let dr = out[d] as f32;
            let dg = out[d + 1] as f32;
            let db = out[d + 2] as f32;
            let da = out[d + 3] as f32 / 255.0;
            let sr = mark_rgba[s] as f32;
            let sg = mark_rgba[s + 1] as f32;
            let sb = mark_rgba[s + 2] as f32;
            let sa = ma;
            let out_a = sa + da * (1.0 - sa);
            if out_a == 0.0 {
                continue;
            }
            out[d] = ((sr * sa + dr * da * (1.0 - sa)) / out_a) as u8;
            out[d + 1] = ((sg * sa + dg * da * (1.0 - sa)) / out_a) as u8;
            out[d + 2] = ((sb * sa + db * da * (1.0 - sa)) / out_a) as u8;
            out[d + 3] = (out_a * 255.0) as u8;
        }
    }
    out
}

/// Draw a vertical fill bar into a full 64×64 buffer. The bar occupies a fixed
/// column on the right side of the icon and fills from the bottom up by
/// `fraction`; the unfilled portion shows a faint track so the bar's full
/// extent reads as a gauge. Colored by `status`.
///
/// Pure function → trivially testable.
pub fn render_bar(fraction: f64, status: Status) -> [u8; ICON_SIZE * ICON_SIZE * 4] {
    let mut px = [0u8; ICON_SIZE * ICON_SIZE * 4];
    let (r, g, b) = status_rgb(status);
    let x0 = ICON_SIZE - BAR_MARGIN - BAR_W;
    let x1 = ICON_SIZE - BAR_MARGIN;
    // Bar height = 80% of the full icon span (previously edge-to-edge),
    // vertically centered so it reads shorter than the icon.
    let bar_h = ((ICON_SIZE - 2 * BAR_MARGIN) as f64 * 0.8) as usize;
    let top = (ICON_SIZE - bar_h) / 2;
    let bottom = top + bar_h;
    let fill = (fraction.clamp(0.0, 1.0) * bar_h as f64).round() as usize;
    for y in top..bottom {
        let from_top = y - top;
        let filled = from_top >= bar_h - fill;
        for x in x0..x1 {
            let i = (y * ICON_SIZE + x) * 4;
            if filled {
                px[i] = r;
                px[i + 1] = g;
                px[i + 2] = b;
            } else {
                px[i] = 60;
                px[i + 1] = 70;
                px[i + 2] = 90;
            }
            px[i + 3] = 255;
        }
    }
    px
}

/// Build the final tray icon for a reading: the Anthropic brand mark on the
/// left, with a vertical fill bar on the right (fill = headline window
/// fraction, colored by status) so the level reads clearly at tray size.
#[cfg(feature = "tray")]
pub fn render_icon(r: &MeterReading) -> [u8; ICON_SIZE * ICON_SIZE * 4] {
    // Left: brand mark, vertically centered, filling the region to the left
    // of the bar. Right: vertical fill bar. No overlap between the two.
    let bar_x0 = ICON_SIZE - BAR_MARGIN - BAR_W;
    const GAP: usize = 2;
    let mark_w = bar_x0 - BAR_MARGIN - GAP; // leave a margin on the left edge, GAP before the bar
    let mark_x0 = BAR_MARGIN;
    let mark_y0 = (ICON_SIZE - mark_w) / 2;
    let mut icon = [0u8; ICON_SIZE * ICON_SIZE * 4];
    if let Some((mark, src_w)) = load_mark(ICON_SIZE) {
        for y in 0..mark_w {
            for x in 0..mark_w {
                let sx = (x as f32 / mark_w as f32 * src_w as f32).min(src_w as f32 - 1.0) as usize;
                let sy = (y as f32 / mark_w as f32 * src_w as f32).min(src_w as f32 - 1.0) as usize;
                let s = (sy * src_w + sx) * 4;
                if mark[s + 3] == 0 {
                    continue;
                }
                let d = ((mark_y0 + y) * ICON_SIZE + (mark_x0 + x)) * 4;
                icon[d..d + 4].copy_from_slice(&mark[s..s + 4]);
            }
        }
    }
    // Overlay the vertical bar on the right (fully opaque where present).
    let bar = render_bar(gauge_fraction(r).unwrap_or(0.0), r.status);
    for (d, p) in icon.iter_mut().zip(bar.iter()) {
        if *p > 0 {
            *d = *p;
        }
    }
    icon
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

/// The reading to drive the single tray icon: the first provider in the list.
/// (Multi-provider tray icons are a future milestone; the tooltip still
/// summarizes all providers.)
/// The reading the tray icon represents.
///
/// D8: the store snapshot is id-sorted, so `first()` was *always* Anthropic
/// when present — the one gauge on the panel showed the alphabetically-first
/// provider rather than the one the user should be watching. Picks the worst
/// status (unknown > rate_limited > warning > active), tie-broken by the
/// highest window fill, matching how `StateFile::headline` chooses, so the
/// tray and the dashboard agree. A stable sort keeps the id order as the final
/// tiebreak, so the icon never jitters between equals.
pub fn primary(readings: &[MeterReading]) -> Option<&MeterReading> {
    let rank = |s: Status| match s {
        Status::Unknown => 0,
        Status::RateLimited => 1,
        Status::Warning => 2,
        Status::Active => 3,
    };
    readings
        .iter()
        .enumerate()
        .min_by(|(ia, a), (ib, b)| {
            rank(a.status)
                .cmp(&rank(b.status))
                // Highest fill first (f64 is not `Ord`, so `total_cmp`); an exact
                // tie keeps the earlier id, so the choice stays stable.
                .then_with(|| fill_of(b).total_cmp(&fill_of(a)))
                // `min_by` returns the *first* minimum, so equal keys resolve to
                // the lower index — no jitter between equals.
                .then_with(|| ia.cmp(ib))
        })
        .map(|(_, r)| r)
}

/// The headline fill percentage used for tie-breaking (0.0 when the provider
/// reports no window).
fn fill_of(r: &MeterReading) -> f64 {
    r.headline_window().map(|w| w.used_fraction).unwrap_or(0.0)
}

#[cfg(feature = "tray")]
mod runtime {
    use super::*;
    use anyhow::{Context, Result};

    /// Owns the `tray_icon::TrayIcon` and pushes updates (icon + tooltip)
    /// each refresh. Constructing one is the "attach" step — it fails soft
    /// when no tray display is available (e.g. no StatusNotifierWatcher).
    pub struct TrayRuntime {
        icon: tray_icon::TrayIcon,
    }

    impl TrayRuntime {
        /// Create the tray icon from the initial reading. Returns an error if
        /// the tray can't attach (e.g. no `org.kde.StatusNotifierWatcher` on
        /// the session bus).
        pub fn new(initial: &MeterReading) -> Result<Self> {
            let rgba = render_icon(initial).to_vec();
            let icon = tray_icon::Icon::from_rgba(rgba, ICON_SIZE as u32, ICON_SIZE as u32)
                .context("building tray icon from RGBA")?;
            let icon = tray_icon::TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip(tooltip(initial))
                .build()
                .context("attaching to system tray (is a StatusNotifierWatcher available?)")?;
            Ok(Self { icon })
        }

        /// Push a fresh icon + tooltip. Cheap enough to call every refresh.
        pub fn update(&self, r: &MeterReading) -> Result<()> {
            let rgba = render_icon(r).to_vec();
            let icon = tray_icon::Icon::from_rgba(rgba, ICON_SIZE as u32, ICON_SIZE as u32)
                .context("building tray icon from RGBA")?;
            self.icon
                .set_icon(Some(icon))
                .context("setting tray icon")?;
            self.icon
                .set_tooltip(Some(tooltip(r)))
                .context("setting tray tooltip")?;
            Ok(())
        }
    }
}

#[cfg(feature = "tray")]
pub use runtime::TrayRuntime;

#[cfg(test)]
mod tests {
    use super::*;
    use llmedometer_core::meter::{Capabilities, WindowReading};

    fn reading(frac: f64, binding: bool) -> MeterReading {
        MeterReading {
            provider: "test".into(),
            display_name: "Test".into(),
            fetched_at: chrono::Utc::now(),
            windows: vec![WindowReading::from_percent(
                "5-hour session",
                frac * 100.0,
                None,
                binding,
            )],
            balance: None,
            status: Status::Active,
            notes: vec![],
            capabilities: Capabilities::default(),
        }
    }

    fn named(id: &str, status: Status, frac: f64) -> MeterReading {
        let mut r = reading(frac, true);
        r.provider = id.to_string();
        r.status = status;
        r
    }

    #[test]
    fn primary_picks_the_worst_status_not_the_first_id() {
        // D8: the snapshot is id-sorted, so `first()` was always Anthropic.
        let rs = [
            named("anthropic", Status::Active, 10.0),
            named("openai", Status::RateLimited, 5.0),
            named("deepseek", Status::Warning, 90.0),
        ];
        assert_eq!(primary(&rs).unwrap().provider, "openai");
    }

    #[test]
    fn primary_breaks_status_ties_by_highest_fill() {
        let rs = [
            named("anthropic", Status::Warning, 30.0),
            named("openai", Status::Warning, 85.0),
        ];
        assert_eq!(primary(&rs).unwrap().provider, "openai");
        // An exact tie resolves to the earlier id, so the icon never jitters.
        let rs = [
            named("anthropic", Status::Warning, 85.0),
            named("openai", Status::Warning, 85.0),
        ];
        assert_eq!(primary(&rs).unwrap().provider, "anthropic");
    }

    #[test]
    fn primary_of_empty_is_none() {
        assert!(primary(&[]).is_none());
    }

    #[test]
    fn gauge_fraction_prefers_binding() {
        let mut r = reading(0.3, false);
        r.windows
            .push(WindowReading::from_percent("7-day week", 70.0, None, true));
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
    fn composite_mark_preserves_bar_and_adds_center() {
        // A fully-opaque white mark square of 30x30.
        let mark_w = 8;
        let mut mark = vec![0u8; mark_w * mark_w * 4];
        for c in mark.chunks_mut(4) {
            c[0] = 255;
            c[1] = 255;
            c[2] = 255;
            c[3] = 255;
        }
        let bar = render_bar(0.5, Status::Active);
        let out = composite_mark(&bar, &mark, mark_w, 30);
        // Center pixel should now be white (mark over ring).
        let mid = ICON_SIZE / 2;
        let idx = (mid * ICON_SIZE + mid) * 4;
        assert!(out[idx] > 200 && out[idx + 1] > 200 && out[idx + 2] > 200);
        // Bar pixels below the centered mark (bar: cols 40..56, rows 13..51)
        // should still be present.
        let eidx = (ICON_SIZE - 15) * ICON_SIZE + 48;
        assert!(out[eidx * 4 + 3] > 0, "bar should survive compositing");
    }

    #[cfg(feature = "tray")]
    #[test]
    fn render_icon_loads_and_composites() {
        let r = reading(0.29, true);
        let icon = render_icon(&r);
        let opaque = icon.chunks(4).filter(|c| c[3] > 0).count();
        assert!(
            opaque > 200,
            "expected a visible icon, got {opaque} opaque px"
        );
    }
}
