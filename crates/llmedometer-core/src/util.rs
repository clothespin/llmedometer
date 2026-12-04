//! Small helpers shared by more than one crate or provider.
//!
//! Everything here is pure and has exactly one implementation, so a bug fix
//! lands once instead of in the five copies it used to live in.

/// Clamp a string to `n` *characters* for display, marking a cut with `…`.
///
/// Char-based, not byte-based, so a cut never splits a UTF-8 sequence and an
/// ellipsis never replaces a partial glyph. Used for the `detail` of an
/// `ProviderError::Http`, where a provider's HTML error page must not flood a
/// one-line terminal readout.
pub fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let cut: String = s.chars().take(n).collect();
        format!("{cut}…")
    }
}

/// Time remaining until `reset`, as a compact countdown: `"now"`, `"3d 4h"`,
/// `"2h 14m"`, `"7m"`.
///
/// The one countdown formatter for every surface — the console's
/// `resets in …` line and `--doctor`'s probe table both rendered this from
/// their own copies, which drifted in name only. The waybar module has a
/// third, *clock-time* formatter (`HH:MM`), which is a different question and
/// stays there.
pub fn human_countdown(
    reset: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let delta = reset.signed_duration_since(now);
    if delta.num_seconds() <= 0 {
        return "now".to_string();
    }
    let secs = delta.num_seconds() as i64;
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_exact_strings_pass_through() {
        assert_eq!(truncate("boom", 10), "boom");
        assert_eq!(truncate("boom", 4), "boom");
        assert_eq!(truncate("", 4), "");
    }

    #[test]
    fn long_strings_are_cut_with_an_ellipsis() {
        assert_eq!(truncate("abcdefgh", 3), "abc…");
    }

    #[test]
    fn cutting_counts_characters_not_bytes() {
        // 3 chars = 6 bytes in UTF-8; a byte-based cut would be invalid here.
        assert_eq!(truncate("日本語で", 3), "日本語…");
    }

    #[test]
    fn countdown_buckets_by_day_hour_minute() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-17T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let at = |secs: i64| now + chrono::Duration::seconds(secs);
        assert_eq!(human_countdown(at(-5), now), "now");
        assert_eq!(human_countdown(at(0), now), "now");
        assert_eq!(human_countdown(at(59), now), "0m");
        assert_eq!(human_countdown(at(420), now), "7m");
        assert_eq!(human_countdown(at(3600), now), "1h 0m");
        assert_eq!(human_countdown(at(8460), now), "2h 21m");
        assert_eq!(human_countdown(at(90000), now), "1d 1h");
    }
}
