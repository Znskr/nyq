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
            c if c.is_control() => push_escape(&mut out, c),
            c => out.push(c),
        }
    }
    out
}

/// Whether `text` contains a control character that [`escape_controls`] makes
/// visible (newlines are already visible as line breaks).
pub(crate) fn has_controls(text: &str) -> bool {
    text.chars().any(|c| c != '\n' && c.is_control())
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
}
