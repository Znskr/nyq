//! Byte-faithful escaping for security-review text.
//!
//! Terminal control characters must never disappear from text a user is asked
//! to approve: escaping them makes the exact input reviewable while keeping the
//! terminal inert. Newlines remain line breaks; every other control character
//! becomes visible text.

/// Warning shown above approval text that needed control-byte escaping.
pub(crate) const CONTROL_WARNING: &str =
    "⚠ raw control characters are shown escaped in this preview";

/// `text` with every terminal control character except `\n` rendered visibly.
pub(crate) fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            c if c.is_control() || is_unicode_format(c) => push_escape(&mut out, c),
            c => out.push(c),
        }
    }
    out
}

/// Whether `text` contains a control or invisible format character that
/// [`escape_controls`] makes visible (newlines are already visible as line breaks).
pub(crate) fn has_controls(text: &str) -> bool {
    text.chars()
        .any(|c| (c != '\n' && c.is_control()) || is_unicode_format(c))
}

/// Unicode General_Category=Cf (format) characters, including bidi controls,
/// zero-width characters and U+FEFF. Ranges are Unicode 16.0.
pub(crate) fn is_unicode_format(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

fn push_escape(out: &mut String, c: char) {
    let cp = c as u32;
    if cp <= 0x7f {
        out.push_str(&format!("\\x{cp:02x}"));
    } else {
        out.push_str(&format!("<U+{cp:04X}>"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_become_visible_without_consuming_what_follows() {
        assert_eq!(escape_controls("a\nb"), "a\nb");
        assert_eq!(escape_controls("a\tb"), "a\\x09b");
        assert_eq!(escape_controls("a\rb"), "a\\x0db");
        assert_eq!(escape_controls("\u{1b}[2Jhi"), "\\x1b[2Jhi");
        assert_eq!(
            escape_controls("\u{1b}]52;c;eA==\u{7}ok"),
            "\\x1b]52;c;eA==\\x07ok"
        );
        assert_eq!(escape_controls("a\u{7f}b"), "a\\x7fb");
        assert_eq!(escape_controls("a\u{85}b"), "a<U+0085>b");
        assert!(has_controls("a\tb"));
        assert!(!has_controls("a\nb"));
        assert!(!has_controls("plain"));
    }

    #[test]
    fn unicode_format_characters_are_visible() {
        for (c, escaped) in [
            ('\u{202e}', "<U+202E>"),
            ('\u{202a}', "<U+202A>"),
            ('\u{2066}', "<U+2066>"),
            ('\u{2069}', "<U+2069>"),
            ('\u{200b}', "<U+200B>"),
            ('\u{200d}', "<U+200D>"),
            ('\u{feff}', "<U+FEFF>"),
            ('\u{ad}', "<U+00AD>"),
            ('\u{e0001}', "<U+E0001>"),
        ] {
            assert_eq!(escape_controls(&format!("a{c}b")), format!("a{escaped}b"));
            assert!(has_controls(&c.to_string()));
        }
        for ordinary in ['é', '中', '\u{314}'] {
            assert!(!is_unicode_format(ordinary));
        }
    }
}
