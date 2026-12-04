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
}
