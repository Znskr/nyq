//! The entries of a compaction summary. The model writes sections of bullets
//! for the turns being replaced; nyq numbers them, carries the numbered
//! entries of earlier summaries over word for word, and marks what it cannot
//! find in the conversation.

use std::collections::BTreeMap;

/// Numbered sections and the letter of their entries.
const NUMBERED: [(&str, char); 5] = [
    ("Goals", 'G'),
    ("Decisions", 'D'),
    ("Intent log", 'I'),
    ("Open questions", 'Q'),
    ("Files touched", 'F'),
];
/// Sections that only describe the present: a new summary replaces them.
const CURRENT: [&str; 2] = ["Build and test state", "Next step"];
/// Which entries go first when there are too many: the log, then files.
const DROP_ORDER: [char; 5] = ['I', 'F', 'Q', 'D', 'G'];

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    kind: char,
    /// 0 until nyq numbers it.
    number: usize,
    text: String,
}

#[derive(Debug, Default)]
struct Notes {
    entries: Vec<Entry>,
    current: BTreeMap<&'static str, String>,
    /// Text outside every known section.
    other: String,
}

/// `D12` as its letter and number.
fn id(raw: &str) -> Option<(char, usize)> {
    let mut chars = raw.chars();
    let kind = chars.next()?;
    let digits = chars.as_str();
    (digits.len() <= 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok().map(|n| (kind, n)))
        .flatten()
}

fn is_none(text: &str) -> bool {
    matches!(
        text.trim_matches(|c: char| !c.is_alphanumeric()),
        "" | "none" | "None"
    )
}

impl Notes {
    fn parse(text: &str) -> Self {
        enum At {
            Other,
            Entries(char),
            Current(&'static str),
        }
        let mut notes = Notes::default();
        let mut at = At::Other;
        for line in text.lines() {
            if let Some(heading) = line.strip_prefix("## ") {
                let heading = heading.trim().trim_end_matches(':');
                at = if let Some((_, kind)) = NUMBERED.iter().find(|(name, _)| *name == heading) {
                    At::Entries(*kind)
                } else if let Some(name) = CURRENT.iter().find(|name| **name == heading) {
                    At::Current(name)
                } else {
                    At::Other
                };
                continue;
            }
            match at {
                At::Other => {
                    notes.other.push_str(line);
                    notes.other.push('\n');
                }
                At::Current(name) => {
                    let body = notes.current.entry(name).or_default();
                    body.push_str(line);
                    body.push('\n');
                }
                At::Entries(kind) => {
                    let bullet = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
                    let more =
                        bullet.is_none() && notes.entries.last().is_some_and(|e| e.kind == kind);
                    if more {
                        if !line.trim().is_empty() {
                            let entry = notes.entries.last_mut().expect("checked above");
                            entry.text.push('\n');
                            entry.text.push_str(line.trim_end());
                        }
                        continue;
                    }
                    let text = bullet.unwrap_or(line).trim();
                    let numbered = text
                        .strip_prefix('[')
                        .and_then(|t| t.split_once("] "))
                        .and_then(|(raw, rest)| Some((id(raw)?, rest)))
                        .filter(|((k, _), _)| *k == kind);
                    let (number, text) = match numbered {
                        Some(((_, number), rest)) => (number, rest),
                        None => (0, text),
                    };
                    if !is_none(text) {
                        notes.entries.push(Entry {
                            kind,
                            number,
                            text: text.to_string(),
                        });
                    }
                }
            }
        }
        notes
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.current.values().all(|t| t.trim().is_empty())
    }

    fn highest(&self, kind: char) -> usize {
        let numbers = self.entries.iter().filter(|e| e.kind == kind);
        numbers.map(|e| e.number).max().unwrap_or(0)
    }

    fn add(&mut self, kind: char, text: String) {
        let number = self.highest(kind) + 1;
        self.entries.push(Entry { kind, number, text });
    }

    fn render(&self) -> String {
        let mut sections = Vec::new();
        for (name, kind) in NUMBERED {
            let lines: Vec<String> = self
                .entries
                .iter()
                .filter(|e| e.kind == kind)
                .map(|e| format!("- [{kind}{}] {}", e.number, e.text))
                .collect();
            if !lines.is_empty() {
                sections.push(format!("## {name}\n{}", lines.join("\n")));
            }
        }
        for name in CURRENT {
            let body = self.current.get(name).map_or("", |t| t.trim());
            if !is_none(body) {
                sections.push(format!("## {name}\n{body}"));
            }
        }
        sections.join("\n\n")
    }
}

/// `(replaces D3) text` as D3 and the text.
fn replaces(text: &str) -> Option<((char, usize), &str)> {
    let rest = text.strip_prefix("(replaces ")?;
    let (raw, rest) = rest.split_once(')')?;
    Some((id(raw.trim())?, rest.trim_start_matches(':').trim()))
}

/// What an entry's claims are checked against.
pub(super) struct Sources<'a> {
    /// Everything the summarized part and the summary request say.
    pub(super) text: &'a str,
    /// The highest saved turn and tool call; 0 when none are saved.
    pub(super) turns: usize,
    pub(super) tools: usize,
    /// Saved tool calls of this compaction that failed.
    pub(super) failed: &'a [usize],
}

impl Sources<'_> {
    /// `text`, with what cannot be confirmed named at its end.
    fn check(&self, text: String) -> String {
        let mut doubts = Vec::new();
        for value in text.split('`').skip(1).step_by(2) {
            let value = value.trim();
            if value.chars().count() >= 3
                && !self.text.contains(value)
                && !value.split_whitespace().all(|w| cited(w).is_some())
            {
                doubts.push(format!("`{value}` is not in the conversation"));
            }
        }
        let cites: Vec<(char, usize)> = text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter_map(cited)
            .collect();
        if self.turns > 0 {
            for &(kind, number) in &cites {
                let known = if kind == 'T' { self.tools } else { self.turns };
                if number == 0 || number > known {
                    doubts.push(format!("there is no {kind}{number}"));
                }
            }
        }
        let lower = text.to_lowercase();
        let says = |words: &[&str]| words.iter().any(|w| lower.contains(w));
        if let [('T', number)] = cites.as_slice() {
            if self.failed.contains(number)
                && says(&["passed", "succeeded", "successful"])
                && !says(&["fail", "error", "not "])
            {
                doubts.push(format!("T{number} failed"));
            }
        }
        doubts.dedup();
        if doubts.is_empty() {
            text
        } else {
            format!("{text} [check: {}]", doubts.join("; "))
        }
    }
}

/// A turn (`M3`) or tool call (`T12`) an entry names.
fn cited(word: &str) -> Option<(char, usize)> {
    id(word).filter(|(kind, _)| matches!(kind, 'M' | 'T'))
}

/// The new summary text: `earlier`'s entries unchanged, then what `written`
/// adds, at most about `room` characters of entries.
pub(super) fn merge(earlier: &str, written: &str, sources: &Sources, room: usize) -> String {
    let mut notes = Notes::parse(earlier);
    notes.current.clear();
    let other = std::mem::take(&mut notes.other);
    // From before entries were numbered, or free text.
    let old = std::mem::take(&mut notes.entries);
    for entry in old {
        if entry.number > 0 {
            notes.entries.push(entry);
        } else {
            notes.add(entry.kind, entry.text);
        }
    }
    if notes.entries.is_empty() && !other.trim().is_empty() {
        let text = other.split_whitespace().collect::<Vec<_>>().join(" ");
        notes.add('I', text);
    }

    let new = Notes::parse(written);
    let free = new.is_empty();
    for entry in new.entries {
        let (gone, text) = match replaces(&entry.text) {
            Some((old, text)) => (Some(old), text.to_string()),
            None => (None, entry.text),
        };
        let same = |e: &Entry| e.kind == entry.kind && e.text == text;
        if notes.entries.iter().any(same) {
            continue;
        }
        // Numbered first: a replaced entry's number is not used again.
        notes.add(entry.kind, sources.check(text));
        if let Some((kind, number)) = gone.filter(|(kind, _)| *kind == entry.kind) {
            let added = notes.entries.last_mut().expect("just added");
            if added.number != number {
                added.text.push_str(&format!(" (replaces {kind}{number})"));
                notes
                    .entries
                    .retain(|e| (e.kind, e.number) != (kind, number));
            }
        }
    }
    notes.current = new.current;
    for text in notes.current.values_mut() {
        *text = sources.check(text.trim().to_string());
    }

    let mut size: usize = notes.entries.iter().map(|e| e.text.len() + 10).sum();
    let mut dropped = 0;
    for kind in DROP_ORDER {
        while size > room {
            // The newest entry of a kind stays: it holds the numbering.
            if notes.entries.iter().filter(|e| e.kind == kind).count() < 2 {
                break;
            }
            let oldest = notes.entries.iter().position(|e| e.kind == kind);
            let entry = notes.entries.remove(oldest.expect("counted above"));
            size -= entry.text.len() + 10;
            dropped += 1;
        }
    }

    let mut out = notes.render();
    if dropped > 0 {
        // First, where no later reader takes it for part of an entry.
        out = format!(
            "({dropped} older entries were left out for length; earlier summaries have them.)\n\n{out}"
        );
    }
    // A model that ignored the format still said something.
    if free {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(written.trim());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCES: Sources = Sources {
        text: "cargo test in src/a.rs says E0308",
        turns: 3,
        tools: 9,
        failed: &[4],
    };

    #[test]
    fn later_summaries_only_add_numbered_entries() {
        let first = merge(
            "",
            "Here you go.\n## Goals\n- Fix the parser\n  and its tests\n- (none)\n## Decisions\n* Keep the lexer\n\
             ## Open questions\n(none)\n## Next step\nRun it.",
            &SOURCES,
            10_000,
        );
        assert_eq!(
            first,
            "## Goals\n- [G1] Fix the parser\n  and its tests\n\n## Decisions\n- [D1] Keep the lexer\n\n\
             ## Next step\nRun it."
        );
        let second = merge(
            &first,
            "## Goals\n- Add docs\n## Decisions\n- Keep the lexer\n- (replaces D1) Rewrite the lexer\n- Use `cargo test`\n\
             ## Next step\nWrite docs.",
            &SOURCES,
            10_000,
        );
        assert_eq!(
            second,
            "## Goals\n- [G1] Fix the parser\n  and its tests\n- [G2] Add docs\n\n\
             ## Decisions\n- [D2] Rewrite the lexer (replaces D1)\n- [D3] Use `cargo test`\n\n\
             ## Next step\nWrite docs."
        );
        // Entries stay when a later model ignores the format, or says nothing new.
        let third = merge(&second, "All quiet.", &SOURCES, 10_000);
        assert!(third.starts_with("## Goals\n- [G1] Fix the parser"));
        assert!(
            third.contains("[D3]") && third.ends_with("\n\nAll quiet."),
            "{third}"
        );
    }

    #[test]
    fn older_summaries_are_numbered_and_free_text_is_kept() {
        let old = "## Goals\n- Ship it\n## Intent log\n- tried A";
        let out = merge(old, "## Intent log\n- tried B", &SOURCES, 10_000);
        assert_eq!(
            out,
            "## Goals\n- [G1] Ship it\n\n## Intent log\n- [I1] tried A\n- [I2] tried B"
        );
        assert_eq!(merge("", "Just text.", &SOURCES, 10_000), "Just text.");
        assert_eq!(
            merge("Just\ntext.", "## Goals\n- Go", &SOURCES, 10_000),
            "## Goals\n- [G1] Go\n\n## Intent log\n- [I1] Just text."
        );
    }

    #[test]
    fn unconfirmed_claims_are_marked() {
        let check = |text: &str| SOURCES.check(text.to_string());
        for fine in [
            "`cargo test` in `src/a.rs` (T9, M3)",
            "T4 failed with `E0308`",
            "the T4 run did not pass; error E0308",
            "`T4` and a `x`",
        ] {
            assert_eq!(check(fine), fine);
        }
        assert_eq!(
            check("edited `src/b.rs` (T10)"),
            "edited `src/b.rs` (T10) [check: `src/b.rs` is not in the conversation; there is no T10]"
        );
        assert_eq!(
            check("all tests passed (T4)"),
            "all tests passed (T4) [check: T4 failed]"
        );
    }

    #[test]
    fn the_oldest_log_entries_make_room() {
        let log: String = (0..50)
            .map(|i| format!("- step {i} {}\n", "x".repeat(90)))
            .collect();
        let written = format!("## Goals\n- Ship it\n## Intent log\n{log}");
        let out = merge("", &written, &SOURCES, 1_500);
        assert!(
            out.contains("[G1] Ship it") && out.contains("[I50] step 49"),
            "{out}"
        );
        assert!(!out.contains("[I1] ") && out.contains("older entries were left out"));
        assert!(out.len() < 2_000);
        // Numbering goes on from there.
        let next = merge(&out, "## Intent log\n- more", &SOURCES, 1_500);
        assert!(next.contains("[I51] more"), "{next}");
    }
}
