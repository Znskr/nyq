//! Named settings profiles: `--profile <name>` or `NYQ_PROFILE` selects an
//! overlay applied between the user's settings and the project's (the
//! project's tighten-only rules still apply after it).
//!
//! Built-ins ship as TOML next to this file and are compiled in;
//! `~/.nyq/profiles/<name>.toml` overrides a built-in of the same name or
//! adds a private profile.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde_json::{Map, Value};

/// One resolved profile: the overlay merged between user and project layers.
pub struct Profile {
    pub name: String,
    pub settings: Map<String, Value>,
    /// "built-in" or the file it was read from (shown in warnings/dumps).
    pub source: String,
}

/// Profiles compiled into the binary.
const BUILTIN: &[(&str, &str)] = &[
    ("default", include_str!("profiles/default.toml")),
    ("minimal", include_str!("profiles/minimal.toml")),
    ("ci", include_str!("profiles/ci.toml")),
    ("sdk", include_str!("profiles/sdk.toml")),
];

/// The names `--profile` accepts out of the box.
pub fn builtin_names() -> Vec<&'static str> {
    BUILTIN.iter().map(|(name, _)| *name).collect()
}

/// Profile names become file names under `~/.nyq/profiles`, so they are
/// restricted to a safe shape.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Where a user-defined or overriding profile lives.
fn user_path(home: &Path, name: &str) -> PathBuf {
    home.join("profiles").join(format!("{name}.toml"))
}

/// The profile this run asked for: `--profile`, else `NYQ_PROFILE`.
pub fn requested_name(flag: Option<&str>) -> Result<Option<String>> {
    let name = flag
        .map(str::to_string)
        .or_else(|| std::env::var("NYQ_PROFILE").ok())
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty());
    match name {
        None => Ok(None),
        Some(n) if valid_name(&n) => Ok(Some(n)),
        Some(n) => bail!("invalid profile name `{n}` (letters, digits, `_` and `-` only)"),
    }
}

/// Resolve the requested profile. A file at `~/.nyq/profiles/<name>.toml`
/// beats the built-in of the same name; either may be an empty overlay.
pub fn resolve(home: &Path, flag: Option<&str>) -> Result<Option<Profile>> {
    let Some(name) = requested_name(flag)? else {
        return Ok(None);
    };
    let path = user_path(home, &name);
    if path.is_file() {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        let settings = crate::settings::file::parse_str(&text)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        return Ok(Some(Profile {
            name,
            settings,
            source: path.display().to_string(),
        }));
    }
    for (builtin, toml) in BUILTIN {
        if *builtin == name {
            let settings = crate::settings::file::parse_str(toml)
                .map_err(|e| anyhow::anyhow!("built-in profile `{name}`: {e}"))?;
            return Ok(Some(Profile {
                name: name.to_string(),
                settings,
                source: "built-in".to_string(),
            }));
        }
    }
    bail!(
        "unknown profile `{name}` (built-ins: {}; or add {})",
        builtin_names().join(", "),
        path.display()
    )
}

/// A `[features]` toggle from the resolved settings (`features.<name>`),
/// true unless the layer set it to false. Profiles use these to leave out
/// whole subsystems; projects cannot set them (not in `PROJECT_KEYS`).
pub fn feature(name: &str) -> bool {
    crate::settings::current()
        .extra
        .get("features")
        .and_then(|f| f.get(name))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

#[cfg(test)]
std::thread_local! {
    static CI_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Force the CI profile predicate in one test thread. Tests run in separate
/// threads, so this does not serialize the suite or change user settings.
#[cfg(test)]
pub(crate) fn force_is_ci_for_test(value: Option<bool>) {
    CI_OVERRIDE.with(|cell| cell.set(value));
}

/// The built-in `ci` profile. Scrubbing and untrusted instruction handling
/// key off the profile name, not a setting a repository file could flip.
pub fn is_ci() -> bool {
    #[cfg(test)]
    if let Some(value) = CI_OVERRIDE.with(|cell| cell.get()) {
        return value;
    }
    crate::settings::profile_name().as_deref() == Some("ci")
}

/// Whether a network-using git invocation is permitted in this run. CI denies
/// it unless the user explicitly opted in through user-level settings; the
/// sandbox's network flag alone is not git-credential consent.
pub fn network_git_allowed() -> bool {
    !is_ci() || crate::settings::current().ci_allow_network_git
}

fn static_argv(cmd: &str, explicit_pattern: bool) -> Option<Vec<String>> {
    let tokens = crate::command_effect::lex(cmd)?;
    let mut out = Vec::new();
    for token in tokens {
        let crate::command_effect::Token::Word(word) = token else {
            return None;
        };
        if explicit_pattern {
            // `*` is the only supported wildcard syntax. Other expansion
            // characters are never treated as pattern syntax or literal-safe
            // input because the lexer cannot distinguish why it marked the
            // word dynamic.
            if word
                .text
                .chars()
                .any(|c| matches!(c, '$' | '`' | '?' | '[' | ']' | '{' | '}' | '~'))
            {
                return None;
            }
        } else if word.dynamic {
            return None;
        }
        out.push(word.text);
    }
    (!out.is_empty()).then_some(out)
}

fn word_pattern_matches(pattern: &str, word: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == word;
    }
    let mut rest = word;
    let mut first = true;
    let parts: Vec<&str> = pattern.split('*').collect();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            first = false;
            continue;
        }
        if first && i == 0 {
            let Some(next) = rest.strip_prefix(part) else {
                return false;
            };
            rest = next;
        } else if let Some(at) = rest.find(part) {
            rest = &rest[at + part.len()..];
        } else {
            return false;
        }
        first = false;
    }
    pattern.ends_with('*') || rest.is_empty()
}

/// Whether an explicit argv pattern matches a fully lexed argv. Ordinary
/// pattern entries match word-for-word; `*` may match inside one word, and a
/// final standalone `*` is the only way to accept a variable-length tail.
fn argv_pattern_matches(pattern: &[String], argv: &[String]) -> bool {
    if pattern.last().is_some_and(|p| p == "*") {
        let fixed = &pattern[..pattern.len() - 1];
        return argv.len() >= fixed.len()
            && fixed
                .iter()
                .zip(argv.iter())
                .all(|(p, w)| word_pattern_matches(p, w));
    }
    argv.len() == pattern.len()
        && pattern
            .iter()
            .zip(argv.iter())
            .all(|(p, w)| word_pattern_matches(p, w))
}

pub(crate) fn ci_entry_matches(entry: &str, command: &str) -> bool {
    let Some(pattern) = static_argv(entry, true) else {
        return false;
    };
    let Some(argv) = static_argv(command, false) else {
        return false;
    };
    argv_pattern_matches(&pattern, &argv)
}

/// Whether a shell command is on the user-configured CI allowlist.
///
/// Entries match the exact argv after shell quote removal. Nothing after `--`
/// and no unlisted flag is accepted implicitly. The only broadening syntax is
/// an explicit `*` written by the user: inside a word it matches text in that
/// argv word, and a final standalone `*` matches any remaining tail. Shell
/// control operators, substitutions, dynamic words, other glob characters and
/// malformed quoting never match. Project settings cannot contribute entries.
fn ci_entries_allowed_shape(entries: &[String], command: &str, cmd_fallback: bool) -> bool {
    // Prefer refusal to false exactness: `cmd` does not implement the POSIX
    // quoting semantics the matcher used, so even a lexically exact grant can
    // execute a different argv there.
    !cmd_fallback && entries.iter().any(|entry| ci_entry_matches(entry, command))
}

fn ci_command_allowed_shape(command: &str, cmd_fallback: bool) -> bool {
    ci_entries_allowed_shape(
        &crate::settings::current().ci_allowed_commands,
        command,
        cmd_fallback,
    )
}

pub fn ci_command_allowed(command: &str, cwd: &Path, extra: &[PathBuf]) -> bool {
    let _ = (cwd, extra);
    is_ci() && ci_command_allowed_shape(command, crate::sandbox::shell_is_cmd_fallback())
}

/// Whether a user exactly allowlisted this command but it was refused solely
/// because the shell is the Windows `cmd` fallback.
pub(crate) fn ci_command_refused_for_cmd_fallback(command: &str) -> bool {
    is_ci()
        && crate::sandbox::shell_is_cmd_fallback()
        && crate::settings::current()
            .ci_allowed_commands
            .iter()
            .any(|entry| ci_entry_matches(entry, command))
}

/// `headless = true` in a profile makes the session run in print mode.
pub fn headless() -> bool {
    crate::settings::current()
        .extra
        .get("headless")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The `verify.required` flag the `ci` profile sets: the task engine's
/// background verifier runs whenever a build system is detected
/// (`crate::task::TaskOptions::current`).
pub fn verify_required() -> bool {
    crate::settings::current()
        .extra
        .get("verify")
        .and_then(|v| v.get("required"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// A profile's default command timeout for the `bash` tool, when set.
pub fn command_timeout() -> Option<u64> {
    crate::settings::current().command_timeout_secs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_parse() {
        for (name, toml) in BUILTIN {
            crate::settings::file::parse_str(toml).unwrap_or_else(|e| {
                panic!("built-in profile `{name}` does not parse: {e}");
            });
        }
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("minimal-ci_v2"));
        assert!(!valid_name("../evil"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/b"));
    }

    #[test]
    fn resolves_builtin_and_user_override() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path();
        let p = resolve(home, Some("minimal")).unwrap().unwrap();
        assert_eq!(p.name, "minimal");
        assert_eq!(p.source, "built-in");
        assert_eq!(
            p.settings
                .get("command_timeout_secs")
                .and_then(Value::as_u64),
            Some(300)
        );

        std::fs::create_dir_all(home.join("profiles")).unwrap();
        std::fs::write(user_path(home, "minimal"), "command_timeout_secs = 60\n").unwrap();
        let p = resolve(home, Some("minimal")).unwrap().unwrap();
        assert_eq!(
            p.settings
                .get("command_timeout_secs")
                .and_then(Value::as_u64),
            Some(60)
        );
        assert!(p.source.ends_with("minimal.toml"));

        std::fs::write(user_path(home, "mine"), "theme = \"dark\"\n").unwrap();
        let p = resolve(home, Some("mine")).unwrap().unwrap();
        assert_eq!(
            p.settings.get("theme").and_then(Value::as_str),
            Some("dark")
        );
    }

    #[test]
    fn unknown_profile_fails() {
        let t = tempfile::tempdir().unwrap();
        assert!(resolve(t.path(), Some("nope")).is_err());
        assert!(resolve(t.path(), Some("../x")).is_err());
        assert!(resolve(t.path(), None).unwrap().is_none());
    }

    #[test]
    fn ci_exact_grants_refuse_the_cmd_fallback() {
        let grants = vec!["cargo test".to_string()];
        assert!(ci_entries_allowed_shape(&grants, "cargo test", false));
        assert!(!ci_entries_allowed_shape(&grants, "cargo test", true));
        assert!(!ci_entries_allowed_shape(
            &grants,
            "cargo test -- '--test-threads=1'",
            true
        ));
    }

    #[test]
    fn ci_entries_match_exact_argv_or_explicit_wildcards() {
        assert!(ci_entry_matches("cargo test", "cargo test"));
        assert!(ci_entry_matches("cargo test", "cargo 'test'"));
        assert!(!ci_entry_matches("cargo test", "cargo test --workspace"));
        assert!(!ci_entry_matches(
            "cargo test",
            "cargo test -- --test-threads=1"
        ));
        assert!(!ci_entry_matches("cargo test", "cargo test; echo no"));
        assert!(!ci_entry_matches("cargo test", "cargo test $(echo no)"));
        assert!(ci_entry_matches(
            "cargo test -- --test-threads=*",
            "cargo test -- --test-threads=1"
        ));
        assert!(!ci_entry_matches(
            "cargo test -- --test-threads=*",
            "cargo test -- --test-threads=1 --nocapture"
        ));
        assert!(ci_entry_matches(
            "cargo test -- *",
            "cargo test -- --test-threads=1 --nocapture"
        ));
        assert!(ci_entry_matches("cargo test -- *", "cargo test --"));
        assert!(ci_entry_matches("npm run build", "npm run build"));
        assert!(!ci_entry_matches(
            "npm run build",
            "npm run build --if-present"
        ));
    }
}
