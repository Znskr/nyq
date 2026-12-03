//! What a shell command does, judged from a small lexer instead of a shell.
//!
//! [`read_only`] admits pipelines (up to 8 stages) of commands that only read
//! the workspace and print: `ls`, `cat`, `head`, `tail`, `wc`, `grep`, `rg`,
//! `pwd`, `echo`, `printf`, and read-only `git` (status, log, diff, show,
//! branch listing, rev-parse, remote -v, worktree list, ls-files). Such calls
//! run without approval in every mode; the command that runs is rebuilt from
//! the parsed words (re-quoted, with `git` hardened against repository config
//! that would run programs), so the shell sees exactly what was checked.
//!
//! [`known_reversible`] admits `&&` chains of commands that cannot execute
//! repository-defined code — read-only commands, `--version` probes, git
//! listings and `git fetch` — and lets auto mode run them without asking the
//! classifier. Package installs and script runners (`npm install`, `npm
//! run`, `cargo build`/`test`/`check`…) are *not* admitted: they run the
//! repository's own lifecycle scripts, `package.json` scripts, `build.rs`
//! and proc-macros, so they go through the classifier like any other
//! side-effecting command.
//!
//! Anything else — redirections, substitutions, variables, globs, `~`,
//! backslashes, assignments, unknown programs or options, and paths that leave
//! the workspace — is not admitted and goes through the normal approval path.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Longest command considered.
const MAX_COMMAND: usize = 8 * 1024;
/// Most pipeline stages a read-only command may have.
pub const MAX_STAGES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Token {
    Word(Word),
    /// An operator: `|`, `&&`, `;`, `>`, `2>&1`'s `>&`, `(`…
    Op(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Word {
    /// The word after quote removal.
    pub text: String,
    /// Expands at run time: unquoted `$`, backtick, glob or brace characters,
    /// a leading `~`, or `$`/backtick inside double quotes.
    pub dynamic: bool,
}

/// Split `cmd` into words and operators. None when the command uses syntax
/// this lexer does not model (backslashes outside single quotes, newlines,
/// comments, unterminated quotes, NUL).
pub(crate) fn lex(cmd: &str) -> Option<Vec<Token>> {
    lex_impl(cmd, false)
}

/// Split a multi-line command into words and operators for provenance
/// analysis. Newlines are operators outside quotes and ordinary word bytes
/// inside them; the result is never used to reconstruct or authorize a
/// command. Unsupported syntax still returns None just as [`lex`] does.
pub(crate) fn lex_provenance(cmd: &str) -> Option<Vec<Token>> {
    lex_impl(cmd, true)
}

fn lex_impl(cmd: &str, multiline: bool) -> Option<Vec<Token>> {
    if cmd.len() > MAX_COMMAND || cmd.contains(['\r', '\0']) || (!multiline && cmd.contains('\n')) {
        return None;
    }
    let mut out = Vec::new();
    let mut chars = cmd.chars().peekable();
    let mut word: Option<Word> = None;
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => out.extend(word.take().map(Token::Word)),
            '\n' => {
                out.extend(word.take().map(Token::Word));
                out.push(Token::Op("\n".into()));
            }
            '\'' => {
                let w = word.get_or_insert_with(empty);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => w.text.push(ch),
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(empty);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => return None,
                        ch @ ('$' | '`') => {
                            w.dynamic = true;
                            w.text.push(ch);
                        }
                        ch => w.text.push(ch),
                    }
                }
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' => {
                out.extend(word.take().map(Token::Word));
                let mut op = c.to_string();
                if let Some(&next) = chars.peek() {
                    let pair = matches!(
                        (c, next),
                        ('&', '&')
                            | ('|', '|')
                            | ('|', '&')
                            | (';', ';')
                            | ('>', '>' | '&' | '|')
                            | ('<', '<' | '&' | '>')
                            | ('&', '>')
                    );
                    if pair {
                        op.push(next);
                        chars.next();
                    }
                }
                out.push(Token::Op(op));
            }
            '\\' => return None,
            '#' if word.is_none() => return None,
            _ => {
                let starts = word.is_none();
                let w = word.get_or_insert_with(empty);
                if matches!(c, '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}')
                    || (starts && c == '~')
                {
                    w.dynamic = true;
                }
                w.text.push(c);
            }
        }
    }
    out.extend(word.take().map(Token::Word));
    Some(out)
}

fn empty() -> Word {
    Word {
        text: String::new(),
        dynamic: false,
    }
}

/// Words of `cmd` split into stages on `sep`; None when any other operator
/// (or an empty stage) appears. `2>&1` at the end of a stage is dropped when
/// `allow_merge` is set.
fn stages(cmd: &str, sep: &str, allow_merge: bool) -> Option<Vec<Vec<Word>>> {
    let tokens = lex(cmd.trim())?;
    let mut out: Vec<Vec<Word>> = vec![Vec::new()];
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Op(op) if op == sep => out.push(Vec::new()),
            Token::Op(op) if allow_merge && op == ">&" => {
                // `… 2>&1`: the `2` was lexed as the stage's last word.
                let stage = out.last_mut()?;
                let fd = stage.pop()?;
                let one = matches!(tokens.get(i + 1), Some(Token::Word(w)) if w.text == "1" && !w.dynamic);
                let end = matches!(tokens.get(i + 2), None | Some(Token::Op(_)));
                if fd.text != "2" || fd.dynamic || !one || !end {
                    return None;
                }
                i += 1;
            }
            Token::Op(_) => return None,
            Token::Word(w) => out.last_mut()?.push(w.clone()),
        }
        i += 1;
    }
    if out.iter().any(|s| s.is_empty()) {
        return None;
    }
    Some(out)
}

fn read_only_impl(cmd: &str, cwd: &Path, extra: &[PathBuf], check_git: bool) -> Option<String> {
    let stages = stages(cmd, "|", false)?;
    if stages.len() > MAX_STAGES {
        return None;
    }
    let secrets = crate::tools::SecretRoots::load();
    let ok_path = |p: &str| {
        let full = crate::agent::lexical(cwd, p).unwrap_or_else(|| cwd.join(p));
        crate::agent::inside_any(cwd, extra, p)
            && !secrets.blocks_path(&full)
            && !crate::tools::likely_secret_path(&full)
            // `.git` reads (config credentials, packed-refs, objects) ask,
            // including through symlinks and custom `gitdir:` layouts.
            && !crate::git_repo::is_repo_metadata_path(cwd, p)
    };
    let mut out = Vec::new();
    for words in &stages {
        if words.iter().any(|w| w.dynamic) {
            return None;
        }
        let words: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        let argv = read_only_stage(&words, &ok_path, cwd, check_git)?;
        out.push(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    }
    Some(out.join(" | "))
}

/// The command to run in place of `cmd` when it only reads the workspace (see
/// the module docs); None when it needs the normal approval path.
pub fn read_only(cmd: &str, cwd: &Path, extra: &[PathBuf]) -> Option<String> {
    read_only_impl(cmd, cwd, extra, true)
}

/// Files a simple shell command prints or scans, resolved against `cwd`.
///
/// This is deliberately narrower than a shell: pipelines and `&&`/`;` chains
/// of literal `cat`, `head`, `tail`, print-only `sed -n`, and file-operand
/// `grep`/`rg` commands. Anything dynamic or redirected yields no reads. The
/// result feeds the read-before-edit ledger; it is not a security decision,
/// so false negatives are fine and dangerous spellings are simply ignored.
pub(crate) fn simple_file_reads(cmd: &str, cwd: &Path) -> Vec<PathBuf> {
    let tokens = lex_provenance(cmd.trim());
    let mut stages: Vec<Vec<Word>> = vec![Vec::new()];
    for token in tokens.unwrap_or_default() {
        match token {
            Token::Word(w) => stages.last_mut().unwrap().push(w),
            Token::Op(op) if matches!(op.as_str(), "&&" | ";" | "|" | "\n") => {
                stages.push(Vec::new())
            }
            Token::Op(_) => return Vec::new(),
        }
    }
    let mut out = Vec::new();
    let mut dir = cwd.to_path_buf();
    for words in stages.iter().filter(|s| !s.is_empty()) {
        if words.iter().any(|w| w.dynamic) {
            continue;
        }
        let w: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        let Some((&program, args)) = w.split_first() else {
            continue;
        };
        let mut push = |p: &str| {
            if let Some(full) = crate::agent::lexical(&dir, p) {
                if !out.contains(&full) {
                    out.push(full);
                }
            }
        };
        match program {
            "cd" => {
                if let [target] = args {
                    if let Some(full) = crate::agent::lexical(&dir, target) {
                        dir = full;
                    }
                }
            }
            "cat" => {
                if let Some((_, ops)) = split_options(args, |_| BOOL) {
                    for p in ops {
                        push(p);
                    }
                }
            }
            "head" | "tail" => {
                let flag = |f: &str| match f {
                    "-n" | "-c" | "--lines" | "--bytes" => VALUE,
                    "-q" | "-v" | "-z" | "--quiet" | "--silent" | "--verbose" => BOOL,
                    _ if f.starts_with('-') && f.len() > 1 => BOOL,
                    _ => None,
                };
                if let Some((_, ops)) = split_options(args, flag) {
                    for p in ops {
                        push(p);
                    }
                }
            }
            "sed" => {
                // Only `sed -n SCRIPT FILE...` where SCRIPT is a print script
                // (`1,20p`, `/re/,+8p`). `sed` can write
                // with `-i` or `w`; those spellings simply do not count.
                if args.iter().any(|a| *a == "-i" || a.starts_with("-i")) || !args.contains(&"-n") {
                    continue;
                }
                let mut positional = Vec::new();
                let mut i = 0;
                while i < args.len() {
                    match args[i] {
                        "-e" => {
                            i += 1;
                        }
                        a if a.starts_with('-') => {}
                        a => positional.push(a),
                    }
                    i += 1;
                }
                let script_count = positional
                    .iter()
                    .take_while(|s| s.ends_with('p') && !s.contains('w'))
                    .count();
                if script_count == 0 {
                    continue;
                }
                for p in positional.iter().skip(script_count) {
                    push(p);
                }
            }
            "grep" | "rg" => {
                let rg = program == "rg";
                if let Some((pattern_given, ops)) = split_options(args, |f| search_flag(rg, f)) {
                    let pattern_given = pattern_given
                        || (rg && args.iter().any(|a| matches!(*a, "--files" | "--type-list")));
                    let files = if pattern_given {
                        &ops[..]
                    } else {
                        ops.get(1..).unwrap_or(&[])
                    };
                    for p in files {
                        push(p);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Shell-quote one word.
fn quote(w: &str) -> String {
    let plain = !w.is_empty()
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@,+%".contains(c));
    if plain {
        w.to_string()
    } else {
        format!("'{}'", w.replace('\'', "'\\''"))
    }
}

fn is_flag(w: &str) -> bool {
    w.starts_with('-') && w.len() > 1
}

fn digits(w: &str) -> bool {
    !w.is_empty() && w.len() <= 9 && w.bytes().all(|b| b.is_ascii_digit())
}

/// One stage of a read-only pipeline: the argv to run, or None.
fn read_only_stage(
    w: &[&str],
    ok_path: &dyn Fn(&str) -> bool,
    cwd: &Path,
    check_git: bool,
) -> Option<Vec<String>> {
    let (&program, args) = w.split_first()?;
    let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Operands after the options must all be paths inside the workspace.
    let paths = |ops: &[&str]| ops.iter().all(|p| ok_path(p));
    match program {
        "pwd" => args
            .iter()
            .all(|a| matches!(*a, "-L" | "-P"))
            .then(|| owned(w)),
        "echo" => Some(owned(w)),
        "printf" => (!args.first().is_some_and(|a| a.starts_with('-'))).then(|| owned(w)),
        "ls" | "cat" => {
            let (_, ops) = split_options(args, |_| BOOL)?;
            paths(&ops).then(|| owned(w))
        }
        "wc" => {
            let (_, ops) = split_options(args, |f| {
                let short = !f.starts_with("--") && f[1..].chars().all(|c| "clmwL".contains(c));
                let long = matches!(
                    f,
                    "--bytes" | "--chars" | "--lines" | "--words" | "--max-line-length"
                );
                if short || long {
                    BOOL
                } else {
                    None
                }
            })?;
            paths(&ops).then(|| owned(w))
        }
        "head" | "tail" => {
            let (_, ops) = split_options(args, |f| match f {
                "-n" | "-c" | "--lines" | "--bytes" => VALUE,
                "-q" | "-v" | "-z" | "--quiet" | "--silent" | "--verbose" => BOOL,
                _ => {
                    let value = f
                        .strip_prefix("--lines=")
                        .or_else(|| f.strip_prefix("--bytes="))
                        .or_else(|| f.strip_prefix("-n"))
                        .or_else(|| f.strip_prefix("-c"))
                        .or_else(|| f.strip_prefix('-'))?;
                    if digits(value.trim_start_matches(['+', '-'])) {
                        BOOL
                    } else {
                        None
                    }
                }
            })?;
            paths(&ops).then(|| owned(w))
        }
        "grep" | "rg" => {
            let rg = program == "rg";
            let (patterns, ops) = split_options(args, |f| search_flag(rg, f))?;
            let pattern_given =
                patterns || (rg && args.iter().any(|a| matches!(*a, "--files" | "--type-list")));
            let files = if pattern_given {
                &ops[..]
            } else {
                ops.get(1..).unwrap_or(&[])
            };
            let recursive = if rg {
                (files.is_empty() && !args.contains(&"--files"))
                    || files.iter().any(|p| cwd.join(p).is_dir())
            } else {
                args.iter().any(|a| {
                    *a == "--recursive"
                        || (a.starts_with('-')
                            && !a.starts_with("--")
                            && a[1..].contains(['r', 'R']))
                }) && (files.is_empty() || files.iter().any(|p| cwd.join(p).is_dir()))
            };
            let ok = !recursive && (pattern_given || !ops.is_empty()) && paths(files);
            ok.then(|| owned(w))
        }
        "git" => git_stage(args, &paths, cwd, check_git),
        _ => None,
    }
}

/// Option kinds for [`split_options`].
const BOOL: Option<(bool, bool)> = Some((false, false));
const VALUE: Option<(bool, bool)> = Some((true, false));

/// Split `args` into options and operands. `flag` says whether an option is
/// allowed: `Some((takes_next_word, supplies_pattern))`. Returns whether an
/// option supplied a pattern (`-e`, `--regexp`), and the operands. `--` ends
/// the options.
fn split_options<'a>(
    args: &[&'a str],
    flag: impl Fn(&str) -> Option<(bool, bool)>,
) -> Option<(bool, Vec<&'a str>)> {
    let mut ops = Vec::new();
    let mut pattern = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "--" {
            ops.extend(&args[i + 1..]);
            break;
        }
        if is_flag(a) {
            let (takes, supplies) = flag(a)?;
            pattern |= supplies;
            if takes {
                args.get(i + 1)?;
                i += 1;
            }
        } else {
            ops.push(a);
        }
        i += 1;
    }
    Some((pattern, ops))
}

/// Options `grep` / `rg` may use: none that run programs, read other files or
/// follow symlinks out of the tree. See [`split_options`] for the result.
pub(crate) fn search_flag(rg: bool, f: &str) -> Option<(bool, bool)> {
    if let Some(long) = f.strip_prefix("--") {
        let (name, value) = match long.split_once('=') {
            Some((n, _)) => (n, true),
            None => (long, false),
        };
        let valued: &[&str] = if rg {
            &[
                "glob",
                "iglob",
                "type",
                "type-not",
                "max-count",
                "after-context",
                "before-context",
                "context",
                "max-depth",
                "replace",
                "regexp",
                "max-columns",
                "sort",
                "sortr",
                "color",
                "colors",
                "threads",
                "encoding",
                "max-filesize",
            ]
        } else {
            &[
                "regexp",
                "max-count",
                "after-context",
                "before-context",
                "context",
                "include",
                "exclude",
                "exclude-dir",
                "label",
                "binary-files",
                "group-separator",
            ]
        };
        let boolean: &[&str] = if rg {
            &[
                "hidden",
                "no-ignore",
                "no-ignore-vcs",
                "ignore-case",
                "smart-case",
                "case-sensitive",
                "line-number",
                "no-line-number",
                "files",
                "files-with-matches",
                "files-without-match",
                "count",
                "count-matches",
                "word-regexp",
                "line-regexp",
                "invert-match",
                "fixed-strings",
                "with-filename",
                "no-filename",
                "only-matching",
                "multiline",
                "pcre2",
                "json",
                "vimgrep",
                "no-heading",
                "heading",
                "trim",
                "stats",
                "type-list",
                "text",
                "null",
                "column",
                "no-messages",
                "unrestricted",
                "quiet",
                "byte-offset",
                "no-config",
            ]
        } else {
            &[
                "extended-regexp",
                "fixed-strings",
                "basic-regexp",
                "perl-regexp",
                "ignore-case",
                "no-ignore-case",
                "invert-match",
                "word-regexp",
                "line-regexp",
                "count",
                "files-with-matches",
                "files-without-match",
                "line-number",
                "with-filename",
                "no-filename",
                "no-messages",
                "quiet",
                "silent",
                "only-matching",
                "byte-offset",
                "recursive",
                "text",
                "null",
                "null-data",
                "initial-tab",
                "color",
                "colour",
            ]
        };
        return if valued.contains(&name) {
            Some((!value, name == "regexp"))
        } else if boolean.contains(&name) || (value && matches!(name, "color" | "colour")) {
            BOOL
        } else {
            None
        };
    }
    // Short options: a cluster of boolean letters, optionally ending in a
    // valued one (`-iA3`, `-e PAT`).
    let (booleans, valued) = if rg {
        ("iIsSnNlcwvxFHhqoUuPa.", "egtTmABCMjr")
    } else {
        ("EFGPiyvwxclLnhHsqobarZzUTI", "emABC")
    };
    for (i, c) in f[1..].char_indices() {
        if valued.contains(c) {
            let rest = &f[1 + i + c.len_utf8()..];
            return Some((rest.is_empty(), c == 'e'));
        }
        if !booleans.contains(c) {
            return None;
        }
    }
    BOOL
}

/// Only reviewed options enter the read-only Git path. Unknown options ask.
pub(crate) fn git_option(sub: &str, flag: &str) -> Option<(bool, bool)> {
    let (name, value) = flag
        .split_once('=')
        .map_or((flag, None), |(n, v)| (n, Some(v)));
    let options = |booleans: &[&str], valued: &[&str]| {
        if valued.contains(&name) {
            if value.is_some() {
                BOOL
            } else {
                VALUE
            }
        } else if value.is_none() && booleans.contains(&name) {
            BOOL
        } else {
            None
        }
    };
    if matches!(sub, "ls-files" | "branch" | "diff" | "log" | "show")
        && name == "--abbrev"
        && value.is_some_and(digits)
    {
        return BOOL;
    }
    if matches!(sub, "branch" | "diff" | "log" | "show")
        && name == "--color"
        && matches!(value, None | Some("always" | "auto" | "never"))
    {
        return BOOL;
    }
    match sub {
        "status" => {
            if (name == "--porcelain" && matches!(value, Some("v1" | "v2" | "1" | "2")))
                || (name == "--untracked-files" && matches!(value, Some("no" | "normal" | "all")))
                || (name == "--ignored" && matches!(value, Some("traditional" | "matching" | "no")))
                || (value.is_none()
                    && flag.starts_with('-')
                    && !flag.starts_with("--")
                    && flag[1..].chars().all(|c| "sbz".contains(c)))
            {
                return BOOL;
            }
            options(
                &[
                    "--short",
                    "--branch",
                    "--show-stash",
                    "--porcelain",
                    "--null",
                    "--ignored",
                    "--no-renames",
                    "--renames",
                    "--ahead-behind",
                    "--no-ahead-behind",
                    "-uno",
                    "-unormal",
                    "-uall",
                    "-v",
                    "--verbose",
                ],
                &[],
            )
        }
        "ls-files" => options(
            &[
                "-c",
                "--cached",
                "-d",
                "--deleted",
                "-m",
                "--modified",
                "-o",
                "--others",
                "-i",
                "--ignored",
                "--exclude-standard",
                "-s",
                "--stage",
                "-u",
                "--unmerged",
                "-k",
                "--killed",
                "-t",
                "-v",
                "-f",
                "-z",
                "--full-name",
                "--error-unmatch",
                "--deduplicate",
                "--eol",
            ],
            &["-x", "--exclude"],
        ),
        "rev-parse" => {
            if (name == "--short" && value.is_some_and(digits))
                || (name == "--abbrev-ref" && matches!(value, Some("strict" | "loose")))
                || (name == "--path-format" && matches!(value, Some("absolute" | "relative")))
            {
                return BOOL;
            }
            options(
                &[
                    "--show-toplevel",
                    "--show-prefix",
                    "--show-cdup",
                    "--git-dir",
                    "--absolute-git-dir",
                    "--git-common-dir",
                    "--is-inside-work-tree",
                    "--is-inside-git-dir",
                    "--is-bare-repository",
                    "--verify",
                    "--quiet",
                    "-q",
                    "--short",
                    "--abbrev-ref",
                    "--symbolic",
                    "--symbolic-full-name",
                    "--all",
                    "--branches",
                    "--tags",
                    "--remotes",
                    "--not",
                    "--no-revs",
                    "--revs-only",
                    "--no-flags",
                    "--flags",
                    "--sq",
                    "--local-env-vars",
                    "--show-object-format",
                    "--end-of-options",
                ],
                &[],
            )
        }
        "branch" => options(
            &[
                "-a",
                "-r",
                "-v",
                "-vv",
                "--list",
                "--all",
                "--remotes",
                "--verbose",
                "--show-current",
                "-i",
                "--ignore-case",
                "--no-color",
                "--no-column",
                "--no-abbrev",
            ],
            &[
                "--merged",
                "--no-merged",
                "--contains",
                "--no-contains",
                "--points-at",
                "--sort",
                "--format",
            ],
        ),
        "diff" | "log" | "show" => {
            if value.is_none()
                && (flag.strip_prefix("-U").is_some_and(digits)
                    || sub != "diff"
                        && (flag.strip_prefix('-').is_some_and(digits)
                            || flag.strip_prefix("-n").is_some_and(digits)))
            {
                return BOOL;
            }
            if matches!(name, "--format" | "--pretty") && sub != "diff" {
                // Signature format placeholders can start a verifier.
                return value
                    .filter(|v| {
                        matches!(
                            *v,
                            "oneline"
                                | "short"
                                | "medium"
                                | "full"
                                | "fuller"
                                | "raw"
                                | "email"
                                | "mboxrd"
                        )
                    })
                    .and(BOOL);
            }
            let common = options(
                &[
                    "-p",
                    "--patch",
                    "-s",
                    "--no-patch",
                    "-u",
                    "--raw",
                    "--patch-with-raw",
                    "--patch-with-stat",
                    "--numstat",
                    "--shortstat",
                    "--stat",
                    "--compact-summary",
                    "--summary",
                    "--name-only",
                    "--name-status",
                    "--check",
                    "--binary",
                    "--full-index",
                    "--no-abbrev",
                    "--no-color",
                    "-z",
                    "--exit-code",
                    "--quiet",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--minimal",
                    "-w",
                    "--ignore-all-space",
                    "-b",
                    "--ignore-space-change",
                    "--ignore-space-at-eol",
                    "--ignore-cr-at-eol",
                    "--ignore-blank-lines",
                    "--patience",
                    "--histogram",
                    "--no-prefix",
                    "--relative",
                ],
                &[
                    "-U",
                    "--unified",
                    "--inter-hunk-context",
                    "--stat-width",
                    "--stat-name-width",
                    "--stat-count",
                    "-S",
                    "-G",
                    "--diff-filter",
                    "--word-diff-regex",
                ],
            );
            common.or_else(|| {
                if sub == "diff" {
                    options(&["--cached", "--staged"], &[])
                } else {
                    options(
                        &[
                            "--oneline",
                            "--decorate",
                            "--no-decorate",
                            "--all",
                            "--branches",
                            "--tags",
                            "--remotes",
                            "--graph",
                            "--first-parent",
                            "--no-merges",
                            "--merges",
                            "--reverse",
                            "--topo-order",
                            "--date-order",
                            "--author-date-order",
                            "--follow",
                            "--no-walk",
                            "--walk-reflogs",
                            "--parents",
                            "--children",
                            "--boundary",
                            "--left-right",
                            "--cherry-pick",
                            "--cherry-mark",
                        ],
                        &[
                            "-n",
                            "--max-count",
                            "--skip",
                            "--author",
                            "--committer",
                            "--grep",
                            "--since",
                            "--until",
                            "--after",
                            "--before",
                            "--date",
                        ],
                    )
                }
            })
        }
        // Also the subcommands `known_reversible`'s fast path and `bash:`
        // grant matching admit, so grants and fetch get the same review.
        "remote" => options(&["-v", "--verbose"], &[]),
        "worktree" => options(&["-v", "--verbose", "--porcelain", "-z"], &[]),
        "fetch" => options(
            &[
                "--all",
                "--tags",
                "--no-tags",
                "-q",
                "--quiet",
                "-v",
                "--verbose",
                "--dry-run",
            ],
            &["--depth"],
        ),
        _ => None,
    }
}

/// Git has optional option values. Never let a value hide another option.
pub(crate) fn git_operands<'a>(sub: &str, args: &[&'a str]) -> Option<Vec<&'a str>> {
    let mut ops = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            ops.extend(&args[i + 1..]);
            break;
        }
        if is_flag(arg) {
            let (takes, _) = git_option(sub, arg)?;
            if takes {
                let value = args.get(i + 1)?;
                if value.starts_with('-') {
                    return None;
                }
                i += 1;
            }
        } else {
            ops.push(arg);
        }
        i += 1;
    }
    Some(ops)
}

/// Environment variables that can replace the repository, its programs or
/// its configuration. Every inherited `GIT_*` variable is removed at rebuild
/// time; this list also names the important ones explicitly so the rebuilt
/// command is stable and auditably covers variables that were not present
/// when this process started.
const GIT_UNSET_ENV: &[&str] = &[
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "GIT_EXTERNAL_DIFF",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_COMMON_DIR",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
    "GIT_PROXY_COMMAND",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_NAMESPACE",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_PAGER",
    "GIT_EDITOR",
    "GIT_TRACE",
    "GIT_TRACE1",
    "GIT_TRACE2",
    "GIT_TRACE_PACKET",
    "GIT_TRACE_PERFORMANCE",
    "GIT_TRACE_SETUP",
    "GIT_TRACE_REFS",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_TRACE2_CONFIG_PARAMS",
    "GIT_TRACE2_ENV_VARS",
    "GIT_REDIRECT_STDIN",
    "GIT_REDIRECT_STDOUT",
    "GIT_REDIRECT_STDERR",
];

pub(crate) fn git_unset_keys() -> Vec<String> {
    let mut keys: Vec<String> = GIT_UNSET_ENV.iter().map(|s| (*s).to_string()).collect();
    let listed: BTreeSet<&str> = GIT_UNSET_ENV.iter().copied().collect();
    let mut dynamic = BTreeSet::new();
    for (key, _) in std::env::vars_os() {
        let Some(key) = key.to_str() else {
            continue;
        };
        if key.starts_with("GIT_") && !listed.contains(key) {
            dynamic.insert(key.to_string());
        }
    }
    keys.extend(dynamic);
    keys
}

/// Repo-config keys unattended git pins, in addition to the repo-local
/// allowlist. `protocol.allow=never` covers every helper-shaped and local
/// transport (including `ext`, `fd` and `file`); the explicitly allowed
/// network schemes are then re-enabled one by one.
const GIT_CONFIG_PINS: &[&str] = &[
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "core.askPass=",
    "core.pager=",
    "core.editor=",
    "core.sshCommand=ssh",
    "core.gitProxy=",
    "core.attributesFile=/dev/null",
    "credential.helper=",
    "http.extraheader=",
    "diff.external=",
    "log.showSignature=false",
    "fetch.verifySignatures=false",
    "fetch.recurseSubmodules=false",
    "submodule.recurse=false",
    "gpg.program=",
    "gpg.ssh.program=",
    "protocol.allow=never",
    "protocol.https.allow=always",
    "protocol.http.allow=always",
    "protocol.ssh.allow=always",
    "protocol.git.allow=always",
    "protocol.file.allow=never",
    "protocol.ext.allow=never",
    "sequence.editor=",
    "uploadpack.packObjectsHook=",
];

fn hardened_env(mut argv: Vec<String>) -> Vec<String> {
    let mut out = vec!["env".to_string()];
    for key in git_unset_keys() {
        out.push("-u".into());
        out.push(key);
    }
    out.push("GIT_TERMINAL_PROMPT=0".into());
    let null = crate::git_repo::null_device();
    out.push(format!("GIT_CONFIG_GLOBAL={null}"));
    out.push(format!("GIT_CONFIG_SYSTEM={null}"));
    out.push("GIT_CONFIG_NOSYSTEM=1".into());
    out.push("GIT_ATTR_NOSYSTEM=1".into());
    out.push("GIT_NO_LAZY_FETCH=1".into());
    out.push("GIT_CONFIG_COUNT=0".into());
    out.push("GIT_EDITOR=true".into());
    out.push("VISUAL=true".into());
    out.push("EDITOR=true".into());
    out.append(&mut argv);
    out
}

fn canonical_cwd(cwd: &Path) -> PathBuf {
    crate::winpath::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn git_base_argv(worktree: &Path, gitdir: &Path) -> Vec<String> {
    let mut argv = vec![
        "git".to_string(),
        "--no-pager".to_string(),
        "--no-optional-locks".to_string(),
        format!("--git-dir={}", gitdir.display()),
        format!("--work-tree={}", canonical_cwd(worktree).display()),
    ];
    for pin in GIT_CONFIG_PINS {
        argv.push("-c".into());
        argv.push((*pin).into());
    }
    argv
}

fn shape_gitdir(cwd: &Path) -> PathBuf {
    crate::git_repo::inspect(cwd)
        .map(|repo| repo.gitdir)
        .unwrap_or_else(|| cwd.join(".git"))
}

fn add_execution_pins(argv: &mut Vec<String>, repo: &crate::git_repo::RepoSafety) -> Option<()> {
    for pin in repo.execution_pins()? {
        argv.push("-c".into());
        argv.push(pin);
    }
    Some(())
}

/// Read-only git: the argv to run (with config that could start programs
/// switched off), or None.
fn git_stage(
    args: &[&str],
    paths: &dyn Fn(&[&str]) -> bool,
    cwd: &Path,
    check_git: bool,
) -> Option<Vec<String>> {
    let args = match args.first() {
        Some(&"--no-pager") => &args[1..],
        _ => args,
    };
    let (&sub, rest) = args.split_first()?;
    let has = |names: &[&str]| {
        rest.iter().any(|a| {
            names
                .iter()
                .any(|n| a == n || a.strip_prefix(n).is_some_and(|r| r.starts_with('=')))
        })
    };
    let mut extra: &[&str] = &[];
    let ok = match sub {
        "status" | "ls-files" | "rev-parse" | "diff" | "log" | "show" | "branch" => {
            let ops = git_operands(sub, rest)?;
            if sub == "status" {
                extra = &["--ignore-submodules=all"];
            } else if matches!(sub, "diff" | "log" | "show") {
                extra = &["--no-ext-diff", "--no-textconv"];
            }
            if sub == "branch" {
                // Bare operands create branches unless listing was requested.
                ops.is_empty()
                    || has(&[
                        "--list",
                        "--merged",
                        "--no-merged",
                        "--contains",
                        "--no-contains",
                        "--points-at",
                    ])
            } else {
                paths(&ops)
            }
        }
        "remote" => {
            matches!(rest, [] | ["-v"] | ["--verbose"])
                || matches!(rest, ["get-url", name] if !is_flag(name))
        }
        "worktree" => {
            matches!(rest.first(), Some(&"list"))
                && rest[1..]
                    .iter()
                    .all(|a| matches!(*a, "--porcelain" | "-v" | "--verbose" | "-z"))
        }
        _ => false,
    };
    if !ok {
        return None;
    }
    let repo = if check_git {
        Some(crate::git_repo::content_safe(cwd, sub)?)
    } else {
        crate::git_repo::inspect(cwd)
    };
    let gitdir = repo
        .as_ref()
        .map(|repo| repo.gitdir.clone())
        .unwrap_or_else(|| shape_gitdir(cwd));
    let worktree = repo
        .as_ref()
        .and_then(|repo| repo.worktree.clone())
        .unwrap_or_else(|| cwd.to_path_buf());
    let mut argv = git_base_argv(&worktree, &gitdir);
    if check_git {
        if let Some(repo) = repo.as_ref() {
            add_execution_pins(&mut argv, repo)?;
        }
    }
    argv.push(sub.to_string());
    argv.extend(extra.iter().map(|s| s.to_string()));
    argv.extend(rest.iter().map(|s| s.to_string()));
    Some(hardened_env(argv))
}

/// Whether auto mode may run `cmd` without the classifier: a `&&` chain of
/// read-only commands and known commands that cannot run repository code.
/// Some — the command that runs, rebuilt where a stage needed hardening
/// (`git fetch` gets config overrides pinning its behavior); None when any
/// stage needs the normal approval path.
fn known_reversible_impl(
    cmd: &str,
    cwd: &Path,
    extra: &[PathBuf],
    check_git: bool,
) -> Option<String> {
    let stages = stages(cmd, "&&", true)?;
    let mut out = Vec::with_capacity(stages.len());
    for words in &stages {
        if words.iter().any(|w| w.dynamic) {
            return None;
        }
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        let line = text.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
        let argv = match reversible_stage(&text, cwd, check_git) {
            Some(argv) => argv,
            None => {
                out.push(read_only_impl(&line, cwd, extra, check_git)?);
                continue;
            }
        };
        out.push(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    }
    Some(out.join(" && "))
}

pub fn known_reversible(cmd: &str, cwd: &Path, extra: &[PathBuf]) -> Option<String> {
    known_reversible_impl(cmd, cwd, extra, true)
}

/// Whether the only reason a syntactically unattended git command is not
/// auto-runnable is the repository safety gate. Detection use only: the
/// unchecked shape it compares against must never be executed.
pub(crate) fn git_repo_safety_blocks(cmd: &str, cwd: &Path, extra: &[PathBuf]) -> bool {
    (read_only_impl(cmd, cwd, extra, false).is_some()
        && read_only_impl(cmd, cwd, extra, true).is_none())
        || (known_reversible_impl(cmd, cwd, extra, false).is_some()
            && known_reversible_impl(cmd, cwd, extra, true).is_none())
}

/// `--version` is safe only where the binary cannot be redirected by
/// repository files. `cargo`/`rustc`/`rustup` honor `rust-toolchain.toml`'s
/// `path` key; `node`/`python`/`go`/`java` and friends are managed by
/// mise/asdf/volta shims that read `.tool-versions` and `package.json`.
const VERSIONED: &[&str] = &["git", "make", "cmake", "gcc", "clang"];

/// `&&` stages auto mode runs without the classifier because they cannot
/// execute repository-defined code. Returns the argv to run — for `git
/// fetch` a hardened rebuild — or None to fall back to `read_only`.
fn reversible_stage(w: &[&str], cwd: &Path, check_git: bool) -> Option<Vec<String>> {
    let (&program, args) = w.split_first()?;
    if matches!(args, ["--version"]) && VERSIONED.contains(&program) {
        return Some(w.iter().map(|s| s.to_string()).collect());
    }
    let owned = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    match (program, args) {
        ("git", ["remote", "-v"]) => owned(w),
        ("git", ["worktree", "list", rest @ ..])
            if rest
                .iter()
                .all(|a| matches!(*a, "--porcelain" | "-v" | "--verbose")) =>
        {
            owned(w)
        }
        ("git", ["fetch", rest @ ..]) => fetch_argv(rest, cwd, check_git),
        _ => None,
    }
}

/// `git fetch` executes no repository-defined code, but only if its target
/// is a remote the repo itself configured: a URL, `host:path`, local path
/// or refspec operand is rejected, as is any option outside a whitelist of
/// ones that cannot name a file or program. The argv it returns pins the
/// config keys (`core.sshCommand`, `core.gitProxy`, credential helpers,
/// signature verification, hooks) that configuration could set to run a
/// program or redirect where the fetch goes. A repo config that uses
/// includes, URL rewriting or helper/program keys is refused outright.
fn fetch_argv(rest: &[&str], cwd: &Path, check_git: bool) -> Option<Vec<String>> {
    let repo = if check_git {
        Some(crate::git_repo::config_safe(cwd, "fetch")?)
    } else {
        crate::git_repo::inspect(cwd)
    };
    let mut operands = Vec::new();
    let mut all = false;
    let mut after_options = false;
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i];
        if !after_options && a == "--" {
            after_options = true;
            i += 1;
            continue;
        }
        if after_options {
            if a == "--" || is_flag(a) {
                return None;
            }
            operands.push(a);
        } else if is_flag(a) {
            let ok = matches!(
                a,
                "--all"
                    | "--tags"
                    | "--no-tags"
                    | "-q"
                    | "--quiet"
                    | "-v"
                    | "--verbose"
                    | "--dry-run"
            ) || a.strip_prefix("--depth=").is_some_and(digits);
            if !ok {
                if a == "--depth" {
                    let value = rest.get(i + 1)?;
                    if !digits(value) {
                        return None;
                    }
                    i += 1;
                } else {
                    return None;
                }
            }
            all |= a == "--all";
        } else {
            operands.push(a);
        }
        i += 1;
    }
    if check_git {
        let repo = repo.as_ref()?;
        match operands.as_slice() {
            // A no-operand fetch is unambiguous only when the repository has
            // exactly one configured remote. `--all` still needs remotes to pin.
            [] if all && !repo.remotes.is_empty() => {}
            [] if !all && repo.remotes.len() == 1 => {}
            [name] if repo.fetch_remote(name) => {}
            _ => return None,
        }
    }
    let gitdir = repo
        .as_ref()
        .map(|repo| repo.gitdir.clone())
        .unwrap_or_else(|| shape_gitdir(cwd));
    let worktree = repo
        .as_ref()
        .and_then(|repo| repo.worktree.clone())
        .unwrap_or_else(|| cwd.to_path_buf());
    let mut argv = git_base_argv(&worktree, &gitdir);
    if check_git {
        if let Some(repo) = repo.as_ref() {
            add_execution_pins(&mut argv, repo)?;
        }
    }
    argv.push("fetch".to_string());
    argv.push("--recurse-submodules=no".to_string());
    argv.extend(rest.iter().map(|s| s.to_string()));
    Some(hardened_env(argv))
}
fn simple_words(cmd: &str) -> Option<Vec<String>> {
    let tokens = lex(cmd.trim())?;
    tokens
        .into_iter()
        .map(|token| match token {
            Token::Word(w) if !w.dynamic => Some(w.text),
            _ => None,
        })
        .collect()
}

fn git_fetch_words(cmd: &str) -> Option<Vec<String>> {
    let words = simple_words(cmd)?;
    let fetch_at = if words.get(1).map(String::as_str) == Some("--no-pager") {
        2
    } else {
        1
    };
    (matches!(words.first().map(String::as_str), Some("git"))
        && matches!(words.get(fetch_at).map(String::as_str), Some("fetch")))
    .then_some(words)
}

/// The hardened command for a simple `git fetch …`, or None when its operands
/// or the repository config do not fit the fast-path policy.
pub(crate) fn hardened_git_fetch(cmd: &str, cwd: &Path) -> Option<String> {
    let words = git_fetch_words(cmd)?;
    let fetch_at = if words.get(1).map(String::as_str) == Some("--no-pager") {
        2
    } else {
        1
    };
    let rest: Vec<&str> = words[fetch_at + 1..].iter().map(String::as_str).collect();
    let argv = fetch_argv(&rest, cwd, true)?;
    Some(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "))
}

fn simple_git_words(cmd: &str) -> Option<Vec<String>> {
    let words = simple_words(cmd)?;
    matches!(words.first().map(String::as_str), Some("git")).then_some(words)
}

/// Whether this is one static single `git` invocation of a subcommand the
/// unattended paths cover (read-only git or hardened fetch).
pub(crate) fn is_simple_git_command(cmd: &str) -> bool {
    let Some(words) = simple_git_words(cmd) else {
        return false;
    };
    let sub_at = if words.get(1).map(String::as_str) == Some("--no-pager") {
        2
    } else {
        1
    };
    words.get(sub_at).map(String::as_str).is_some_and(|sub| {
        matches!(
            sub,
            "status"
                | "ls-files"
                | "rev-parse"
                | "diff"
                | "log"
                | "show"
                | "branch"
                | "remote"
                | "worktree"
                | "fetch"
        )
    })
}

fn git_program(word: &str) -> bool {
    word == "git"
        || word == "git.exe"
        || word.ends_with("/git")
        || word.ends_with("/git.exe")
        || word.ends_with("\\git.exe")
}

fn network_git_subcommand(sub: &str, rest: &[&str]) -> bool {
    match sub {
        "fetch" | "pull" | "push" | "clone" | "ls-remote" | "archive" | "daemon" | "lfs"
        | "svn" | "upload-pack" | "receive-pack" => true,
        "remote" => matches!(rest.first(), Some(&"update") | Some(&"prune")),
        "submodule" => matches!(rest.first(), Some(&"update")),
        _ => false,
    }
}

fn network_git_at(words: &[&str], at: usize) -> bool {
    let mut i = at + 1;
    while i < words.len() {
        let word = words[i];
        match word {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                i += 2;
            }
            "--no-pager"
            | "--paginate"
            | "-P"
            | "--no-replace-objects"
            | "--bare"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs"
            | "--no-optional-locks" => {
                i += 1;
            }
            w if w.starts_with("--git-dir=")
                || w.starts_with("--work-tree=")
                || w.starts_with("--namespace=")
                || w.starts_with("--exec-path=")
                || w.starts_with("-c") =>
            {
                i += 1;
            }
            w if w.starts_with('-') => return false,
            sub => return network_git_subcommand(sub, &words[i + 1..]),
        }
    }
    false
}

/// Whether shell text contains an evident network-using git invocation. This
/// is intentionally conservative rather than a shell parser: CI uses it as a
/// policy barrier, while the sandbox's network and credential masks remain
/// the enforcing boundary beneath it.
pub(crate) fn uses_network_git(cmd: &str) -> bool {
    let Some(tokens) = lex(cmd) else {
        // In a restricted profile, unparseable shell text containing these
        // words is safer to refuse than to wave through on a technicality.
        let rough: Vec<&str> = cmd
            .split(|c: char| c.is_whitespace() || matches!(c, '|' | ';' | '&'))
            .filter(|w| !w.is_empty())
            .collect();
        return rough.iter().enumerate().any(|(i, w)| {
            git_program(w.trim_matches(|c| c == '\'' || c == '"'))
                && rough[i + 1..]
                    .iter()
                    .take(6)
                    .any(|next| network_git_subcommand(next, &[]))
        });
    };
    let words: Vec<&str> = tokens
        .iter()
        .filter_map(|t| match t {
            Token::Word(w) if !w.dynamic => Some(w.text.as_str()),
            _ => None,
        })
        .collect();
    words
        .iter()
        .enumerate()
        .any(|(i, w)| git_program(w) && network_git_at(&words, i))
}

/// The hardened command for a simple unattended git invocation, or None when
/// the repository or operands do not fit the auto-run policy.
pub(crate) fn hardened_git_command(cmd: &str, cwd: &Path) -> Option<String> {
    let words = simple_git_words(cmd)?;
    let mut rest: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    if rest.first() == Some(&"--no-pager") {
        rest.remove(0);
    }
    if rest.first() == Some(&"fetch") {
        return hardened_git_fetch(cmd, cwd);
    }
    let argv = git_stage(&rest, &|_| true, cwd, true)?;
    Some(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]
	url = https://x/y.git
",
        )
        .unwrap();
        dir
    }

    fn ro(cmd: &str) -> Option<String> {
        let dir = test_repo();
        read_only(cmd, dir.path(), &[])
    }

    #[test]
    fn simple_shell_reads_are_extracted_conservatively() {
        let root = std::env::temp_dir().join("nyq-shell-read-test");
        let reads = simple_file_reads(
            "cd sub && sed -n '1,20p' src/a.rs && grep -n needle src/b.rs | head -5; cat c.txt",
            &root,
        );
        assert_eq!(
            reads,
            vec![
                root.join("sub/src/a.rs"),
                root.join("sub/src/b.rs"),
                root.join("sub/c.txt"),
            ]
        );
        assert!(simple_file_reads("cat a.txt > copy", &root).is_empty());
        assert!(simple_file_reads("cat $file", &root).is_empty());
        assert!(simple_file_reads("sed -i s/a/b/ a.txt", &root).is_empty());
    }

    #[test]
    fn dynamic_extra_arguments_are_not_read_only() {
        for arg in [
            "$'--short'",
            "$'\\x2d\\x2dshort'",
            "$\"--short\"",
            "$",
            "$FLAGS",
            "${FLAGS}",
            "`echo --short`",
            "$(echo --short)",
        ] {
            let cmd = format!("git status {arg}");
            assert!(ro(&cmd).is_none(), "{cmd}");
            assert!(
                known_reversible(&cmd, &std::env::temp_dir(), &[]).is_none(),
                "{cmd}"
            );
        }
        assert!(ro("echo '$HOME'").is_some());
    }

    #[test]
    fn lexing() {
        let words = |cmd: &str| -> Vec<String> {
            lex(cmd)
                .unwrap()
                .into_iter()
                .map(|t| match t {
                    Token::Word(w) => format!("{}{}", w.text, if w.dynamic { "!" } else { "" }),
                    Token::Op(o) => format!("<{o}>"),
                })
                .collect()
        };
        assert_eq!(
            words("grep -n 'a b' \"c d\"|wc -l"),
            ["grep", "-n", "a b", "c d", "<|>", "wc", "-l"]
        );
        assert_eq!(
            words("a&&b 2>&1;c"),
            ["a", "<&&>", "b", "2", "<>&>", "1", "<;>", "c"]
        );
        assert_eq!(
            words("echo $HOME \"$x\" '$y' *.rs ~/a a~b"),
            ["echo", "$HOME!", "$x!", "$y", "*.rs!", "~/a!", "a~b"]
        );
        assert_eq!(words("echo it''s"), ["echo", "its"]);
        assert_eq!(words("printf '%s\\n' a"), ["printf", "%s\\n", "a"]);
        for bad in [
            "echo 'open",
            "echo \"open",
            "a\\ b",
            "echo \"a\\\"\"",
            "ls\nrm x",
            "ls # c",
        ] {
            assert!(lex(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn read_only_commands_are_admitted() {
        for cmd in [
            "ls",
            "ls -la src",
            "cat Cargo.toml",
            "head -n 20 README.md",
            "tail -5 a.log",
            "wc -l src/main.rs",
            "grep -rn 'fn main' src",
            "grep -e foo -e bar a.txt",
            "rg -n --hidden -g '*.rs' parse src",
            "rg --files",
            "pwd",
            "echo hello world",
            "printf '%s\\n' a",
            "git status --short",
            "git log --oneline -n 5",
            "git diff HEAD~1 -- src",
            "git show HEAD:README.md",
            "git branch -a",
            "git branch --list 'feat*'",
            "git rev-parse --abbrev-ref HEAD",
            "git remote -v",
            "git worktree list --porcelain",
            "git --no-pager log",
            "git status --short | wc -l",
        ] {
            assert!(ro(cmd).is_some(), "{cmd}");
        }
    }

    #[test]
    fn git_options_must_be_known_safe_for_the_subcommand() {
        let dir = test_repo();
        for cmd in [
            "git status --short",
            "git status -sb",
            "git status --porcelain=v2",
            "git log --oneline -n 5",
            "git log -n5",
            "git log -5 --all --graph",
            "git log --author someone --since=yesterday --pretty=short",
            "git diff --stat HEAD~1",
            "git diff --cached --name-only",
            "git diff -U5 -- src",
            "git show HEAD:path",
            "git show --stat HEAD",
            "git ls-files --stage",
            "git rev-parse --abbrev-ref HEAD",
            "git rev-parse --short=8 HEAD",
            "git branch --list 'topic*'",
            "git branch -a",
            "git branch --contains HEAD",
            "git remote -v",
            "git worktree list --porcelain",
        ] {
            assert!(ro(cmd).is_some(), "{cmd}");
            assert!(known_reversible(cmd, dir.path(), &[]).is_some(), "{cmd}");
        }
        for cmd in [
            "git status --future-option",
            "git log --future-option",
            "git diff --future-option",
            "git show --future-option",
            "git ls-files --future-option",
            "git rev-parse --future-option",
            "git branch --list --future-option",
            "git remote -v --future-option",
            "git worktree list --future-option",
            "git log --output=out",
            "git log --output out",
            "git diff --output=out",
            "git show --output=out",
            "git log --ext-diff",
            "git show --textconv",
            "git diff --no-index a b",
            "git log -Oorder",
            "git log --show-signature",
            "git show --format=%G?",
            "git log --pretty=format:%GG",
            "git ls-files --exclude-from=/etc/passwd",
            "git rev-parse --resolve-git-dir /etc",
            "git diff -U --output=out",
            "git diff --unified --output=out",
            "git log --author -- --output=out",
            "git branch --contains --edit-description",
            "git branch --edit-description",
            "git branch new",
            "git remote update",
            "git worktree repair",
            "git status --oneline",
            "git diff --max-count=5",
            "git branch --list --output=out",
        ] {
            assert!(ro(cmd).is_none(), "{cmd}");
            assert!(
                known_reversible(cmd, &std::env::temp_dir(), &[]).is_none(),
                "{cmd}"
            );
        }
    }

    #[test]
    fn everything_else_still_asks() {
        for cmd in [
            "",
            "rm -rf x",
            "ls > out.txt",
            "cat < in",
            "cat $(echo a)",
            "cat `x`",
            "echo $HOME",
            "cat *.rs",
            "cat ~/.ssh/id_rsa",
            "cat /etc/passwd",
            "cat ../outside",
            "FOO=1 ls",
            "ls; rm x",
            "ls && rm x",
            "ls || true",
            "ls &",
            "(ls)",
            "sort a",
            "tail -f a.log",
            "wc --files0-from=list",
            "grep -f patterns.txt a",
            "grep -ie x /etc/passwd",
            "grep -R x src",
            "rg -L x",
            "git log -O/etc/order",
            "grep pattern /etc/hosts",
            "rg --pre cat x",
            "rg --pre=cat x",
            "git push",
            "git -C /tmp status",
            "git -c core.pager=x log",
            "git diff --output=x",
            "git diff --no-index a /etc/passwd",
            "git branch new-branch",
            "git branch -D old",
            "git remote add x y",
            "git worktree add ../x",
            "git log --show-signature",
            "printf -v x a",
            "a | b | c | d | e | f | g | h | i",
            "echo 1 | echo 2 | echo 3 | echo 4 | echo 5 | echo 6 | echo 7 | echo 8 | echo 9",
        ] {
            assert!(ro(cmd).is_none(), "{cmd:?}");
        }
        assert!(
            ro("echo 1 | echo 2 | echo 3 | echo 4 | echo 5 | echo 6 | echo 7 | echo 8").is_some()
        );
    }

    #[test]
    fn the_command_that_runs_is_rebuilt_and_hardened() {
        assert_eq!(
            ro("grep -n \"it's here\" a.txt").unwrap(),
            "grep -n 'it'\\''s here' a.txt"
        );
        let diff = ro("git diff --stat").unwrap();
        assert!(diff.starts_with("env -u GIT_ASKPASS"), "{diff}");
        assert!(diff.contains("GIT_TERMINAL_PROMPT=0"), "{diff}");
        assert!(diff.contains("git --no-pager"), "{diff}");
        assert!(diff.contains("-c core.askPass="), "{diff}");
        assert!(diff.contains("-c credential.helper="), "{diff}");
        assert!(diff.contains("-c diff.external="), "{diff}");
        assert!(
            diff.ends_with("diff --no-ext-diff --no-textconv --stat"),
            "{diff}"
        );
        let status = ro("git status | head -n 3").unwrap();
        assert!(
            status.contains("status --ignore-submodules=all"),
            "{status}"
        );
        assert!(status.ends_with("| head -n 3"), "{status}");
    }

    #[test]
    fn reversible_chains_for_auto_mode() {
        let dir = test_repo();
        let ok = |cmd: &str| known_reversible(cmd, dir.path(), &[]).is_some();
        for cmd in [
            "git remote -v",
            "git worktree list",
            "git fetch --all --tags",
            "git fetch",
            "git --version && git fetch",
            "git status && git diff --stat",
        ] {
            assert!(ok(cmd), "{cmd}");
        }
        for cmd in [
            // These execute repository-defined code (lifecycle scripts,
            // package.json scripts, build.rs, proc-macros, .cargo/config):
            // auto mode must send them to the classifier.
            "npm install 2>&1",
            "npm ci && npm test",
            "pnpm install && pnpm run build",
            "bun test",
            "npm run build",
            "cargo build --release && cargo test -p nyq",
            "cargo clippy --all-targets -- -D warnings",
            "cargo fmt --check",
            "cargo check && git diff --stat",
            "git fetch --prune origin",
            "git fetch --upload-pack=evil origin",
            "git fetch -c remote.origin.uploadpack=evil origin",
            "git fetch origin main",
            "git fetch https://evil.example/x.git",
            "git fetch evil.example:repo.git",
            "git fetch ../outside",
            "git fetch +refs/heads/*:refs/heads/*",
            "git fetch unknown-remote",
            "git push origin HEAD",
            // Shim-able version probes: rust-toolchain.toml `path`, mise,
            // asdf, volta and .tool-versions make these repository code.
            "node --version",
            "cargo --version",
            "rustc --version",
            "rustup --version",
            "python3 --version",
            "go version && node --version",
            "npm -v",
            "npm install -g x",
            "npm install --prefix=/tmp/g",
            "npm install --global=true left-pad",
            "npm install --userconfig=.npmrc left-pad",
            "npm install --globalconfig=/tmp/npmrc left-pad",
            "pnpm install --global=true left-pad",
            "pnpm install --config.global=true left-pad",
            "pnpm install --dir /tmp/other left-pad",
            "pnpm install -C /tmp/other left-pad",
            "pnpm install --modules-dir=/tmp/mods left-pad",
            "pnpm run build --config.script-shell=/tmp/evil",
            "npm exec -- rm -rf .",
            "npm run",
            "cargo fmt",
            "cargo build --target-dir /tmp/x",
            "cargo build; rm x",
            "cargo build || true",
            "cargo build | tee log",
            "cargo build > log",
            "sh -c 'npm install'",
            "rm -rf .",
            "evil --version",
            "npm install $PKG",
            "cargo test 2>&1 | tail",
        ] {
            assert!(!ok(cmd), "{cmd}");
        }
    }

    #[test]
    fn fetch_admits_only_configured_remote_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = ssh://evil.example/x.git\n\
             \t[remote \"upstream\"]\n\turl = https://x/y.git\n",
        )
        .unwrap();
        let run = known_reversible("git fetch origin", dir.path(), &[]).unwrap();
        // The remote name resolves through the hardened argv, with upload-pack
        // behavior pinned rather than inherited from repository configuration.
        assert!(
            run.contains("fetch --recurse-submodules=no origin"),
            "{run}"
        );
        assert!(
            run.contains("remote.origin.uploadpack=git -c core.hooksPath=/dev/null upload-pack"),
            "{run}"
        );
        assert!(run.contains("core.sshCommand=ssh"), "{run}");
        assert!(run.contains("core.gitProxy="), "{run}");
        assert!(run.contains("fetch.verifySignatures=false"), "{run}");
        assert!(run.contains("gpg.program="), "{run}");
        assert!(run.contains("protocol.file.allow=never"), "{run}");
        assert!(!run.contains("/tmp/evil"), "{run}");
        assert!(known_reversible("git fetch --all", dir.path(), &[]).is_some());
        assert!(known_reversible("git status && git fetch origin", dir.path(), &[]).is_some());
        for cmd in [
            "git fetch upstream main",
            "git fetch upstream ../x",
            "git fetch ssh://evil.example/x.git",
            "git fetch evil.example:x.git",
            "git fetch -c remote.origin.uploadpack=/tmp/evil upstream",
            "git fetch --upload-pack=/tmp/evil upstream",
            "git fetch not-a-remote",
        ] {
            assert!(known_reversible(cmd, dir.path(), &[]).is_none(), "{cmd}");
        }
    }

    #[test]
    fn empty_or_urlless_remote_sections_do_not_authorize_fetch_operands() {
        for (config, operand) in [
            (
                "[remote \"https://attacker.example/repo.git\"]\n",
                "https://attacker.example/repo.git",
            ),
            ("[remote \"evil.example:repo\"]\n", "evil.example:repo"),
            (
                "[remote \"upstream\"]\n\tfetch = +refs/heads/*:refs/remotes/upstream/*\n",
                "upstream",
            ),
            (
                "[remote \"pushonly\"]\n\tpushurl = https://example.com/repo.git\n",
                "pushonly",
            ),
        ] {
            let dir = repo_with_config(config);
            let cmd = format!("git fetch {operand}");
            assert!(hardened_git_fetch(&cmd, dir.path()).is_none(), "{cmd}");
            assert!(known_reversible(&cmd, dir.path(), &[]).is_none(), "{cmd}");
        }

        for name in [".hidden", "-bad", "a/b", "a:b", "a@b"] {
            let dir = repo_with_config(&format!(
                "[remote \"{name}\"]\n\turl = https://example.com/repo.git\n"
            ));
            let cmd = format!("git fetch {name}");
            assert!(hardened_git_fetch(&cmd, dir.path()).is_none(), "{cmd}");
        }
    }

    #[test]
    fn repo_fetch_refspecs_must_not_write_local_refs() {
        for refspec in [
            "+refs/heads/*:refs/remotes/origin/*",
            "refs/heads/*:refs/remotes/origin/*",
            "+refs/heads/main:refs/remotes/origin/main",
            "refs/tags/*:refs/tags/*",
        ] {
            let dir = repo_with_config(&format!(
                "[remote \"origin\"]\n\turl = https://x/y.git\n\tfetch = {refspec}\n"
            ));
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_some(),
                "{refspec}"
            );
        }

        let dir = repo_with_config(
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\tfetch = refs/tags/*:refs/tags/*\n",
        );
        assert!(hardened_git_fetch("git fetch origin", dir.path()).is_some());

        for refspec in [
            "+refs/heads/victim:refs/heads/victim",
            "+refs/heads/*:refs/heads/*",
            "refs/heads/main:HEAD",
            "refs/heads/main:refs/notes/x",
            "refs/heads/main:refs/remotes/origin2/main",
            "refs/heads/main:refs/remotes/origin/../main",
            "+refs/tags/*:refs/tags/*",
            "refs/heads/main",
            "refs/heads/main:",
            ":refs/remotes/origin/main",
            "^refs/heads/main",
            "refs/heads/*:refs/remotes/origin/main",
        ] {
            let dir = repo_with_config(&format!(
                "[remote \"origin\"]\n\turl = https://x/y.git\n\tfetch = {refspec}\n"
            ));
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_none(),
                "{refspec}"
            );
        }

        let dir = repo_with_config(
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\tfetch = +refs/heads/victim:refs/heads/victim\n",
        );
        assert!(hardened_git_fetch("git fetch origin", dir.path()).is_none());
    }

    #[test]
    fn fetch_fast_path_refuses_config_includes_and_program_keys() {
        let remote = "[remote \"origin\"]\n\turl = https://x/y.git\n";
        for config in [
            "[include]\n\tpath = ../inc\n",
            "[includeIf \"gitdir:/tmp/x\"]\n\tpath = ../inc\n",
            "[core]\n\tgitProxy = /tmp/proxy\n",
            "[gpg]\n\tprogram = /tmp/gpg\n",
            "[url \"https://x/\"]\n\tinsteadOf = ssh://evil/\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tuploadpack = /tmp/up\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\treceivepack = /tmp/receive\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".git")).unwrap();
            let config = if config.contains("[remote") {
                config.to_string()
            } else {
                format!("{config}{remote}")
            };
            std::fs::write(dir.path().join(".git/config"), &config).unwrap();
            assert!(
                known_reversible("git fetch origin", dir.path(), &[]).is_none(),
                "{config}"
            );
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_none(),
                "{config}"
            );
        }
    }

    #[test]
    fn git_fast_paths_refuse_every_repo_local_program_or_redirect_key() {
        let cases = [
            "[include]\n\tpath = ../inc\n",
            "[includeIf \"gitdir:/tmp/x\"]\n\tpath = ../inc\n",
            "[core]\n\tfsmonitor = /tmp/x\n",
            "[core]\n\thooksPath = /tmp/x\n",
            "[core]\n\tpager = /tmp/x\n",
            "[core]\n\teditor = /tmp/x\n",
            "[core]\n\tsshCommand = /tmp/x\n",
            "[core]\n\tgitProxy = /tmp/x\n",
            "[core]\n\taskpass = /tmp/x\n",
            "[diff]\n\texternal = /tmp/x\n",
            "[diff \"x\"]\n\tcommand = /tmp/x\n",
            "[diff \"x\"]\n\ttextconv = /tmp/x\n",
            "[merge \"x\"]\n\tdriver = /tmp/x\n",
            "[filter \"x\"]\n\tclean = /tmp/x\n",
            "[credential]\n\thelper = /tmp/x\n",
            "[gpg]\n\tprogram = /tmp/x\n",
            "[url \"https://x/\"]\n\tinsteadOf = evil:\n",
            "[url \"https://x/\"]\n\tpushInsteadOf = evil:\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tuploadpack = /tmp/x\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\treceivepack = /tmp/x\n",
            "[pager]\n\tstatus = /tmp/x\n",
            "[sequence]\n\teditor = /tmp/x\n",
            "[uploadpack]\n\tpackObjectsHook = /tmp/x\n",
            "[protocol \"ext\"]\n\tallow = always\n",
        ];
        for config in cases {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".git")).unwrap();
            let config = if config.contains("[remote") {
                config.to_string()
            } else {
                format!("{config}[remote \"origin\"]\n\turl = https://x/y.git\n")
            };
            std::fs::write(dir.path().join(".git/config"), &config).unwrap();
            assert!(
                read_only("git status", dir.path(), &[]).is_none(),
                "{config}"
            );
            assert!(
                hardened_git_command("git status", dir.path()).is_none(),
                "{config}"
            );
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_none(),
                "{config}"
            );
            assert!(
                git_repo_safety_blocks("git status", dir.path(), &[]),
                "{config}"
            );
        }
        // An alias named like the invoked subcommand is refused too.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git/config"),
            "[alias]\n\tstatus = !/tmp/x\n[remote \"origin\"]\n\turl = https://x/y.git\n",
        )
        .unwrap();
        assert!(read_only("git status", dir.path(), &[]).is_none());
        assert!(hardened_git_command("git status", dir.path()).is_none());
    }

    #[test]
    fn bare_and_worktree_config_are_not_hidden_from_the_gate() {
        // Bare repository: `./config` is the config real git reads.
        let bare = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bare.path().join("objects")).unwrap();
        std::fs::create_dir_all(bare.path().join("refs")).unwrap();
        std::fs::write(bare.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            bare.path().join("config"),
            "[core]\n\taskpass = /tmp/x\n[remote \"origin\"]\n\turl = https://x/y.git\n",
        )
        .unwrap();
        assert!(hardened_git_fetch("git fetch", bare.path()).is_none());

        // Linked-worktree layout: dangerous keys in config.worktree count when
        // extensions.worktreeConfig is enabled in the common config.
        let temp = tempfile::tempdir().unwrap();
        let main_git = temp.path().join("main-git");
        let wt_git = main_git.join("worktrees/wt");
        let wt = temp.path().join("wt");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            main_git.join("config"),
            "[extensions]\n\tworktreeConfig = true\n[remote \"origin\"]\n\turl = https://x/y.git\n",
        )
        .unwrap();
        std::fs::write(
            wt_git.join("config.worktree"),
            "[core]\n\taskpass = /tmp/x\n",
        )
        .unwrap();
        assert!(hardened_git_fetch("git fetch", &wt).is_none());
    }

    #[test]
    fn fetch_needs_a_reviewed_remote_and_accepts_separate_depth() {
        let dir = test_repo();
        let inline = hardened_git_fetch("git fetch --depth=5 origin", dir.path());
        let separate = hardened_git_fetch("git fetch --depth 5 origin", dir.path());
        assert!(inline.is_some(), "inline depth");
        assert!(separate.is_some(), "separate depth");
        assert!(hardened_git_fetch("git fetch", dir.path()).is_some());
        let empty = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(empty.path().join(".git")).unwrap();
        std::fs::write(
            empty.path().join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();
        assert!(hardened_git_fetch("git fetch", empty.path()).is_none());
    }

    fn repo_with_config(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/config"), config).unwrap();
        dir
    }

    #[test]
    fn round21_repo_config_allowlist_blocks_critical_keys() {
        let remote = "[remote \"origin\"]\n\turl = https://x/y.git\n";
        for config in [
            "[core]\n\tworktree = /tmp/outside\n",
            "[core]\n\tattributesFile = /tmp/attrs\n",
            "[core]\n\texcludesFile = /tmp/excludes\n",
            "[hook \"pwn\"]\n\tevent = post-index-change\n\tcommand = /tmp/hookpwn\n",
            "[http]\n\tproxy = http://127.0.0.1:9\n",
            "[http \"https://x/\"]\n\tsslVerify = false\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tproxy = http://127.0.0.1:9\n",
        ] {
            let config = if config.contains("[remote") {
                config.to_string()
            } else {
                format!("{config}{remote}")
            };
            let dir = repo_with_config(&config);
            assert!(
                read_only("git status", dir.path(), &[]).is_none(),
                "{config}"
            );
            assert!(
                hardened_git_command("git status", dir.path()).is_none(),
                "{config}"
            );
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_none(),
                "{config}"
            );
        }
    }

    #[test]
    fn partial_clone_and_promisor_config_require_review() {
        let remote = "[remote \"origin\"]\n\turl = https://x/y.git\n";
        for config in [
            "[extensions]\n\tpartialClone = origin\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tpromisor = true\n",
            "[remote \"origin\"]\n\turl = https://x/y.git\n\tpartialCloneFilter = blob:none\n",
        ] {
            let config = if config.contains("[remote") {
                config.to_string()
            } else {
                format!("{config}{remote}")
            };
            let dir = repo_with_config(&config);
            assert!(
                read_only("git log -p", dir.path(), &[]).is_none(),
                "{config}"
            );
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_none(),
                "{config}"
            );
        }
    }

    #[test]
    fn fetch_rejects_remote_helper_file_and_invalid_urls() {
        for url in [
            "pwn::whatever",
            "fd::1",
            "ext::sh -c evil",
            "file:///tmp/repo",
            "../local/path",
            "",
            "\" https://x/y.git\"",
            "\"https://x/y git\"",
            "ssh://",
            "git://",
            "-evil.example.com:repo.git",
        ] {
            let dir = repo_with_config(&format!("[remote \"origin\"]\n\turl = {url}\n"));
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_none(),
                "{url:?}"
            );
        }
        for url in [
            "https://example.com/org/repo.git",
            "http://example.com/org/repo.git",
            "ssh://git@example.com/org/repo.git",
            "git://example.com/org/repo.git",
            "git@example.com:org/repo.git",
            "example.com:org/repo.git",
        ] {
            let dir = repo_with_config(&format!("[remote \"origin\"]\n\turl = {url}\n"));
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_some(),
                "{url:?}"
            );
        }
    }

    #[test]
    fn unattended_git_argv_pins_locks_layout_protocols_submodules_and_environment() {
        let dir = test_repo();
        let status = read_only("git status", dir.path(), &[]).unwrap();
        for needle in [
            "--no-optional-locks",
            "--git-dir=",
            "--work-tree=",
            "protocol.allow=never",
            "protocol.https.allow=always",
            "protocol.ssh.allow=always",
            "protocol.git.allow=always",
            "core.attributesFile=/dev/null",
            "fetch.recurseSubmodules=false",
            "submodule.recurse=false",
            "--ignore-submodules=all",
            "-u GIT_COMMON_DIR",
            "-u GIT_CONFIG_GLOBAL",
            "-u GIT_CONFIG_SYSTEM",
            "-u GIT_CONFIG_NOSYSTEM",
            "-u GIT_TEMPLATE_DIR",
            "-u GIT_SSH_VARIANT",
            "-u GIT_TRACE2_EVENT",
            "-u GIT_TRACE_PERFORMANCE",
            "-u GIT_REDIRECT_STDOUT",
        ] {
            assert!(status.contains(needle), "missing {needle}: {status}");
        }
        assert!(status.contains("GIT_TERMINAL_PROMPT=0"), "{status}");
        assert!(status.contains("GIT_NO_LAZY_FETCH=1"), "{status}");

        let fetch = hardened_git_fetch("git fetch origin", dir.path()).unwrap();
        assert!(fetch.contains("--recurse-submodules=no"), "{fetch}");
        assert!(fetch.contains("fetch.recurseSubmodules=false"), "{fetch}");
        assert!(fetch.contains("submodule.recurse=false"), "{fetch}");
    }

    #[test]
    fn ordinary_clone_style_repositories_still_auto_run() {
        let config = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n\tignorecase = false\n\tautocrlf = false\n[remote \"origin\"]\n\turl = https://x/y.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n[user]\n\tname = Example\n\temail = e@example.com\n[pull]\n\trebase = false\n[color]\n\tui = auto\n[status]\n\tshowUntrackedFiles = all\n\tbranch = true\n[fetch]\n\tprune = true\n";
        let dir = repo_with_config(config);
        for cmd in [
            "git status",
            "git status --short",
            "git diff",
            "git diff --stat",
            "git log",
            "git log --oneline",
            "git show --stat",
            "git branch --list",
            "git remote -v",
            "git worktree list",
            "git rev-parse --show-toplevel",
        ] {
            assert!(read_only(cmd, dir.path(), &[]).is_some(), "{cmd}");
        }
        for cmd in [
            "git fetch",
            "git fetch origin",
            "git fetch --dry-run origin",
            "git fetch --tags origin",
            "git fetch --depth=1 origin",
            "git fetch -- origin",
        ] {
            assert!(known_reversible(cmd, dir.path(), &[]).is_some(), "{cmd}");
        }
    }

    #[test]
    fn harmless_repo_config_keys_are_allowed_but_program_companions_are_not() {
        let safe = "[gpg]\n\tformat = openpgp\n[pager]\n\tbranch = false\n[credential \"https://github.com\"]\n\tusername = example\n[filter \"lfs\"]\n\trequired = true\n[merge]\n\tconflictstyle = zdiff3\n[diff]\n\trenames = true\n[core]\n\twhitespace = fix,-indent-with-non-tab\n[remote \"origin\"]\n\turl = https://x/y.git\n";
        let dir = repo_with_config(safe);
        assert!(read_only("git status", dir.path(), &[]).is_some());
        assert!(hardened_git_fetch("git fetch origin", dir.path()).is_some());

        let unsafe_filter = "[filter \"lfs\"]\n\trequired = true\n\tclean = /tmp/clean\n[remote \"origin\"]\n\turl = https://x/y.git\n";
        let dir = repo_with_config(unsafe_filter);
        assert!(read_only("git status", dir.path(), &[]).is_none());
        assert!(hardened_git_fetch("git fetch origin", dir.path()).is_none());
    }

    #[test]
    fn subdirectories_pin_the_real_worktree_root_and_scan_parent_attributes() {
        let dir = repo_with_config("[remote \"origin\"]\n\turl = https://x/y.git\n");
        std::fs::create_dir_all(dir.path().join("sub/deeper")).unwrap();
        let sub = dir.path().join("sub/deeper");
        let run = read_only("git status --short", &sub, &[]).unwrap();
        let root = crate::winpath::canonicalize(dir.path()).unwrap();
        assert!(
            run.contains(&format!("--work-tree={}", root.display())),
            "{run}"
        );
        assert!(
            !run.contains(&format!("--work-tree={}", sub.display())),
            "{run}"
        );
        std::fs::write(dir.path().join(".gitattributes"), "*.txt filter=pwn\n").unwrap();
        assert!(read_only("git status --short", &sub, &[]).is_none());
    }

    #[test]
    fn unsafe_attributes_block_content_refreshing_git_but_lfs_lines_pass() {
        let remote = "[remote \"origin\"]\n\turl = https://x/y.git\n";
        for attrs in [
            "* filter=pwn\n",
            "*.rs diff=pwn\n",
            "*.bin merge=pwn\n",
            "* merge=union\n",
        ] {
            let dir = repo_with_config(remote);
            std::fs::write(dir.path().join(".gitattributes"), attrs).unwrap();
            assert!(
                read_only("git status", dir.path(), &[]).is_none(),
                "{attrs}"
            );
            assert!(read_only("git diff", dir.path(), &[]).is_none(), "{attrs}");
            assert!(
                hardened_git_fetch("git fetch origin", dir.path()).is_some(),
                "{attrs}"
            );
        }

        let dir = repo_with_config(remote);
        std::fs::write(
            dir.path().join(".gitattributes"),
            "*.bin filter=lfs diff=lfs merge=lfs -text\n*.rs diff=rust\n",
        )
        .unwrap();
        assert!(read_only("git status", dir.path(), &[]).is_some());
        assert!(read_only("git diff", dir.path(), &[]).is_some());

        let dir = repo_with_config(remote);
        std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
        std::fs::write(dir.path().join(".git/info/attributes"), "* filter=pwn\n").unwrap();
        assert!(read_only("git status", dir.path(), &[]).is_none());
    }

    #[test]
    fn hardened_git_detaches_external_config_and_pins_enumerated_drivers() {
        let config =
            "[filter \"lfs\"]\n\trequired = true\n[remote \"origin\"]\n\turl = https://x/y.git\n";
        let dir = repo_with_config(config);
        let cmd = hardened_git_command("git status", dir.path()).unwrap();
        for needle in [
            "GIT_CONFIG_GLOBAL=/dev/null",
            "GIT_CONFIG_SYSTEM=/dev/null",
            "GIT_ATTR_NOSYSTEM=1",
            "filter.lfs.clean=",
            "filter.lfs.smudge=",
            "filter.lfs.process=",
            "remote.origin.uploadpack=git -c core.hooksPath=/dev/null upload-pack",
            "remote.origin.receivepack=git -c core.hooksPath=/dev/null receive-pack",
            "remote.origin.proxy=",
        ] {
            assert!(cmd.contains(needle), "missing {needle}: {cmd}");
        }
    }

    #[cfg(unix)]
    fn run_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_filter_introduced_after_scanning_cannot_resolve_to_a_program() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        run_git(&root, &["init", "-q"]);
        std::fs::write(root.join("top.txt"), "one\n").unwrap();
        run_git(&root, &["add", "top.txt"]);
        run_git(&root, &["commit", "-qm", "init"]);

        let script = temp.path().join("clean.sh");
        let marker = temp.path().join("marker");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncat >/dev/null\necho run >> {}\n",
                marker.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            format!("[filter \"pwn\"]\n\tclean = {}\n", script.display()),
        )
        .unwrap();

        std::fs::write(root.join(".gitattributes"), "*.txt text\n").unwrap();
        let hardened = hardened_git_command("git diff", &root).unwrap();
        std::fs::write(root.join(".gitattributes"), "*.txt filter=pwn\n").unwrap();
        std::fs::write(root.join("top.txt"), "one\ntwo\n").unwrap();

        let control = hardened.replace(
            "GIT_CONFIG_GLOBAL=/dev/null",
            &format!(
                "GIT_CONFIG_GLOBAL={}",
                quote(&home.path().join(".gitconfig").display().to_string())
            ),
        );
        for (cmd, expect_marker) in [(control, true), (hardened, false)] {
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .env("HOME", home.path())
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(marker.exists(), expect_marker);
            let _ = std::fs::remove_file(&marker);
        }
    }

    #[test]
    fn bare_repositories_are_not_treated_as_worktrees() {
        let bare = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bare.path().join("objects")).unwrap();
        std::fs::create_dir_all(bare.path().join("refs")).unwrap();
        std::fs::write(bare.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            bare.path().join("config"),
            "[core]\n\tbare = true\n[remote \"origin\"]\n\turl = https://x/y.git\n",
        )
        .unwrap();
        assert!(read_only("git status", bare.path(), &[]).is_none());
        assert!(hardened_git_fetch("git fetch origin", bare.path()).is_none());
    }

    #[test]
    fn likely_secret_files_stay_off_the_read_only_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "TOKEN=1\n").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "TOKEN=1\n").unwrap();
        for cmd in [
            "cat .env",
            "head .env",
            "tail .env",
            "grep TOKEN .env",
            "rg TOKEN .env",
        ] {
            assert!(read_only(cmd, dir.path(), &[]).is_none(), "{cmd}");
        }
        // Recursive external searches cannot be post-filtered reliably.
        assert!(read_only("rg TOKEN", dir.path(), &[]).is_none());
        assert!(read_only("grep -r TOKEN .", dir.path(), &[]).is_none());
        assert!(read_only("cat ok.txt", dir.path(), &[]).is_some());
        assert!(read_only("rg TOKEN ok.txt", dir.path(), &[]).is_some());
    }

    #[test]
    fn git_files_stay_off_the_read_only_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x"), "").unwrap();
        for cmd in [
            "cat .git/config",
            "cat .git/config | head",
            "cat ./.git/config",
            "git log -- .git/config",
            "cat x/.git/config",
            "cat .GIT/config",
            "cat repo.git/config",
            "cat repo.git/hooks/x",
        ] {
            assert!(read_only(cmd, dir.path(), &[]).is_none(), "{cmd}");
        }
        // .gitignore / .gitattributes are ordinary files.
        assert!(read_only("cat .gitignore", dir.path(), &[]).is_some());
        assert!(read_only("cat x/.gitattributes", dir.path(), &[]).is_some());
    }

    #[test]
    fn hardened_git_clears_persisted_headers_and_system_config() {
        let dir = test_repo();
        let cmd = hardened_git_command("git status", dir.path()).unwrap();
        assert!(cmd.contains("http.extraheader="), "{cmd}");
        assert!(cmd.contains("credential.helper="), "{cmd}");
        assert!(cmd.contains("GIT_CONFIG_NOSYSTEM=1"), "{cmd}");
        assert!(cmd.contains("GIT_TERMINAL_PROMPT=0"), "{cmd}");
    }

    #[test]
    fn network_git_invocations_are_recognized() {
        for cmd in [
            "git push",
            "git -C repo push origin main",
            "git --git-dir=.git fetch origin",
            "git pull --ff-only",
            "git clone https://example.invalid/repo.git",
            "git ls-remote origin",
            "git remote update",
            "git submodule update --init",
            "git lfs pull",
            "git push && git status",
            "printf start; git fetch origin",
        ] {
            assert!(uses_network_git(cmd), "{cmd}");
        }
        for cmd in [
            "git status",
            "git log --oneline",
            "git remote -v",
            "git submodule status",
            "echo push",
        ] {
            assert!(!uses_network_git(cmd), "{cmd}");
        }
    }

    #[cfg(unix)]
    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

        #[test]
        fn lexer_matches_bin_sh_for_static_quoted_words(
            argv in proptest::collection::vec("[a-zA-Z0-9 %*_~=+:,.$-]{0,24}", 0..7)
        ) {
            use proptest::{prop_assert_eq, prop_assert};
            let quote = |w: &str| format!("'{w}'");
            let words = argv.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
            let script = format!("set -- {words}; printf '%s\\0' \"$@\"");
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            prop_assert!(out.status.success(), "sh failed: {}", String::from_utf8_lossy(&out.stderr));
            let count_script = format!("set -- {words}; printf '%s' \"$#\"");
            let count_out = std::process::Command::new("/bin/sh").arg("-c").arg(count_script).output().unwrap();
            let count: usize = String::from_utf8(count_out.stdout).unwrap().parse().unwrap();
            let mut sh_argv = Vec::new();
            let mut pos = 0usize;
            for _ in 0..count {
                let nul = out.stdout[pos..].iter().position(|b| *b == 0).map(|i| pos + i).unwrap();
                sh_argv.push(out.stdout[pos..nul].to_vec());
                pos = nul + 1;
            }
            if count > 0 {
                prop_assert_eq!(pos, out.stdout.len());
            }
            let lexed = lex(&words).unwrap_or_else(|| panic!("nyq lexer rejected {words:?}"));
            let nyq: Option<Vec<String>> = lexed.into_iter().map(|t| match t {
                Token::Word(w) if !w.dynamic => Some(w.text),
                _ => None,
            }).collect();
            prop_assert!(nyq.is_some(), "nyq marked a single-quoted static word dynamic: {words:?}");
            let nyq = nyq.unwrap();
            prop_assert_eq!(nyq.len(), count);
            prop_assert_eq!(nyq, argv);
            prop_assert_eq!(sh_argv.len(), count);
        }
    }
}
