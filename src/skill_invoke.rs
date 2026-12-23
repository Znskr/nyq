//! Skills the user asks for by name in a prompt: a leading `/name`, a
//! `$name` word (from the `$` picker), or "use the NAME skill" at the start.
//! Their instructions go with that turn, so the model does not have to load
//! them. A name in quotes or code, or one the user says not to use, is text.
//! Skills are matched by id (`name`, or `name@location` for a duplicate).

use crate::skills::{self, Skill};

/// `(name, description)` rows for the `/` and `$` pickers.
pub fn entries(skills: &[Skill]) -> Vec<(String, String)> {
    skills
        .iter()
        .map(|s| (s.id.clone(), s.description.clone()))
        .collect()
}

/// The skill a leading `/name` names, unless `is_command` claims the word.
pub fn leading<'a>(
    skills: &'a [Skill],
    text: &str,
    is_command: impl Fn(&str) -> bool,
) -> Option<&'a Skill> {
    let word = text.split_whitespace().next()?;
    let name = word.strip_prefix('/')?;
    if is_command(word) {
        return None;
    }
    skills.iter().find(|s| s.id.eq_ignore_ascii_case(name))
}

/// Every skill `text` names, in the order of `skills`.
pub fn named<'a>(skills: &'a [Skill], text: &str) -> Vec<&'a Skill> {
    skills.iter().filter(|s| names(&s.id, text)).collect()
}

/// Whether `text` names the skill `id`.
pub fn names(id: &str, text: &str) -> bool {
    let name = id.to_lowercase();
    let lower = plain(&text.to_lowercase());
    let words: Vec<&str> = lower.split_whitespace().collect();
    let bare = |w: &str| {
        w.trim_start_matches('(')
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')'])
            .to_string()
    };
    let dollar = format!("${name}");
    if words.first().is_some_and(|w| bare(w) == format!("/{name}"))
        || (0..words.len()).any(|i| bare(words[i]) == dollar && !negated(&words[..i]))
    {
        return true;
    }
    let mut start = words.iter().map(|w| bare(w)).peekable();
    if start.peek().is_some_and(|w| w == "please") {
        start.next();
    }
    let start: Vec<String> = start.take(4).collect();
    let start: Vec<&str> = start.iter().map(String::as_str).collect();
    let name = name.as_str();
    match start.as_slice() {
        ["use" | "using", "the", "skill", n, ..] | ["use" | "using", "skill", n, ..] => *n == name,
        ["use" | "using", "the", n, "skill", ..] | ["use" | "using", n, "skill", ..] => *n == name,
        _ => false,
    }
}

/// `text` without its code (fenced or in backticks) and quoted parts. A quote
/// that is never closed, such as an apostrophe, is ordinary text.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let after_word = out.chars().next_back().is_some_and(char::is_alphanumeric);
        let close = match c {
            '`' => {
                let ticks = rest.len() - rest.trim_start_matches('`').len();
                Some(rest[..ticks].to_string())
            }
            '"' => Some("\"".into()),
            '\u{201c}' => Some("\u{201d}".into()),
            '\u{2018}' => Some("\u{2019}".into()),
            '\'' if !after_word => Some("'".into()),
            _ => None,
        };
        let open = close.as_ref().map_or(c.len_utf8(), |close| {
            if c == '`' {
                close.len()
            } else {
                c.len_utf8()
            }
        });
        let end = close.and_then(|close| {
            let body = &rest[open..];
            body.match_indices(close.as_str())
                .map(|(at, _)| at + close.len())
                // `don't` does not end a single-quoted part.
                .find(|end| c != '\'' || !body[*end..].starts_with(char::is_alphanumeric))
        });
        match end {
            Some(end) => {
                out.push(' ');
                rest = &rest[open + end..];
            }
            None => {
                out.push_str(&rest[..open]);
                rest = &rest[open..];
            }
        }
    }
    out
}

/// Whether the clause that ends in `before` says not to use what follows.
fn negated(before: &[&str]) -> bool {
    let clause = before
        .iter()
        .rev()
        .take_while(|w| !w.ends_with(['.', ',', ';', ':', '!', '?']) && **w != "but")
        .take(5)
        .collect::<Vec<_>>();
    let is = |w: &str, list: &[&str]| list.contains(&w.replace('\u{2019}', "'").as_str());
    let no = clause.iter().position(|w| {
        is(
            w,
            &[
                "don't",
                "dont",
                "not",
                "never",
                "without",
                "avoid",
                "skip",
                "no",
                "can't",
                "cannot",
                "shouldn't",
                "won't",
            ],
        )
    });
    // "don't forget to use $x" asks for it.
    no.is_some_and(|at| {
        !clause[..at]
            .iter()
            .any(|w| is(w, &["forget", "hesitate", "fail"]))
    }) || matches!(clause.as_slice(), [&"of", &"instead", ..])
}

/// The turn text with each skill's instructions ahead of the request.
/// Skills that cannot be read are reported and skipped.
pub fn turn_text(chosen: &[&Skill], text: &str) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut errors = Vec::new();
    for skill in chosen {
        match skills::load_text(skill) {
            Ok(body) => out.push_str(&format!(
                "<skill name=\"{}\">\nThe user explicitly invoked this skill for this request; follow its instructions.\n\n{}</skill>\n\n",
                skill.id, body
            )),
            Err(e) => errors.push(format!("skill {}: {e}", skill.id)),
        }
    }
    out.push_str(text);
    (out, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skills(dir: &std::path::Path) -> Vec<Skill> {
        for name in ["pdf", "review-pr"] {
            let d = dir.join(".agents/skills").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: d\n---\nDo {name} things.\n"),
            )
            .unwrap();
        }
        skills::discover_with(&dir.join("home"), None, dir)
    }

    #[test]
    fn finds_skills_by_slash_dollar_and_words() {
        let dir = tempfile::tempdir().unwrap();
        let all = skills(dir.path());
        let names = |text: &str| {
            named(&all, text)
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("/pdf split this file"), ["pdf"]);
        assert_eq!(names("please $review-pr, and $pdf."), ["pdf", "review-pr"]);
        assert_eq!(names("Use the review-pr skill on #12"), ["review-pr"]);
        assert_eq!(names("Please use skill pdf."), ["pdf"]);
        assert_eq!(names("don't forget to use $pdf"), ["pdf"]);
        assert_eq!(names("it doesn't matter, use $pdf"), ["pdf"]);
        assert_eq!(names("don't use $pdf, use $review-pr"), ["review-pr"]);
        for text in [
            "a pdf about prices",
            "don't use $pdf",
            "do not run the $pdf again",
            "do it without $pdf",
            "read this instead of $pdf",
            "what does `$pdf` do",
            "what does \"$pdf\" mean, and '$review-pr'?",
            "run\n```\necho $pdf\n```",
            "you could use the pdf skill",
            "use the pdfs skill",
        ] {
            assert!(names(text).is_empty(), "{text}");
        }
        assert!(names("cost is $5").is_empty());
        assert_eq!(
            leading(&all, "/pdf x", |_| false).map(|s| s.name.as_str()),
            Some("pdf")
        );
        assert!(leading(&all, "/pdf x", |c| c == "/pdf").is_none());
        assert!(leading(&all, "pdf", |_| false).is_none());

        let (text, errors) = turn_text(&named(&all, "$pdf go"), "$pdf go");
        assert!(errors.is_empty());
        assert!(text.starts_with("<skill name=\"pdf\">"), "{text}");
        assert!(text.contains("Do pdf things."));
        assert!(text.ends_with("</skill>\n\n$pdf go"));
    }
}
