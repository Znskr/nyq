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
    if cmd.len() > MAX_COMMAND || cmd.contains(['\n', '\r', '\0']) {
        return None;
    }
    let mut out = Vec::new();
    let mut chars = cmd.chars().peekable();
    let mut word: Option<Word> = None;
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => out.extend(word.take().map(Token::Word)),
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

/// The command to run in place of `cmd` when it only reads the workspace (see
/// the module docs); None when it needs the normal approval path.
pub fn read_only(cmd: &str, cwd: &Path, extra: &[PathBuf]) -> Option<String> {
    let stages = stages(cmd, "|", false)?;
    if stages.len() > MAX_STAGES {
        return None;
    }
    let secrets = crate::tools::SecretRoots::load();
    let ok_path = |p: &str| {
        crate::agent::inside_any(cwd, extra, p)
            && !secrets.blocks_path(&cwd.join(p))
            // `.git` reads (config credentials, packed-refs, objects) ask.
            && !p.split(['/', '\\']).any(|c| {
                let c = c.trim_end_matches(['.', ' ']).to_ascii_lowercase();
                c == ".git" || c.ends_with(".git")
            })
    };
    let mut out = Vec::new();
    for words in &stages {
        if words.iter().any(|w| w.dynamic) {
            return None;
        }
        let words: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        let argv = read_only_stage(&words, &ok_path)?;
        out.push(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    }
    Some(out.join(" | "))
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
fn read_only_stage(w: &[&str], ok_path: &dyn Fn(&str) -> bool) -> Option<Vec<String>> {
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
            let ok = (pattern_given || !ops.is_empty()) && paths(files);
            ok.then(|| owned(w))
        }
        "git" => git_stage(args, &paths),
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

/// Read-only git: the argv to run (with config that could start programs
/// switched off), or None.
fn git_stage(args: &[&str], paths: &dyn Fn(&[&str]) -> bool) -> Option<Vec<String>> {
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
            if matches!(sub, "diff" | "log" | "show") {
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
    let argv = [
        "git",
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "log.showSignature=false",
        sub,
    ]
    .iter()
    .chain(extra)
    .chain(rest)
    .map(|s| s.to_string())
    .collect();
    Some(argv)
}

/// Whether auto mode may run `cmd` without the classifier: a `&&` chain of
/// read-only commands and known commands that cannot run repository code.
/// Some — the command that runs, rebuilt where a stage needed hardening
/// (`git fetch` gets config overrides pinning its behavior); None when any
/// stage needs the normal approval path.
pub fn known_reversible(cmd: &str, cwd: &Path, extra: &[PathBuf]) -> Option<String> {
    let stages = stages(cmd, "&&", true)?;
    let mut out = Vec::with_capacity(stages.len());
    for words in &stages {
        if words.iter().any(|w| w.dynamic) {
            return None;
        }
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        let line = text.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
        let argv = match reversible_stage(&text, cwd) {
            Some(argv) => argv,
            None => {
                out.push(read_only(&line, cwd, extra)?);
                continue;
            }
        };
        out.push(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "));
    }
    Some(out.join(" && "))
}

/// `--version` is safe only where the binary cannot be redirected by
/// repository files. `cargo`/`rustc`/`rustup` honor `rust-toolchain.toml`'s
/// `path` key; `node`/`python`/`go`/`java` and friends are managed by
/// mise/asdf/volta shims that read `.tool-versions` and `package.json`.
const VERSIONED: &[&str] = &["git", "make", "cmake", "gcc", "clang"];

/// `&&` stages auto mode runs without the classifier because they cannot
/// execute repository-defined code. Returns the argv to run — for `git
/// fetch` a hardened rebuild — or None to fall back to `read_only`.
fn reversible_stage(w: &[&str], cwd: &Path) -> Option<Vec<String>> {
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
        ("git", ["fetch", rest @ ..]) => fetch_argv(rest, cwd),
        _ => None,
    }
}

/// The git dir for `cwd`: `.git` itself, or the `gitdir:` pointer a linked
/// worktree leaves there, then its `commondir` if the worktree splits one.
fn git_dir(cwd: &Path) -> Option<PathBuf> {
    let dotgit = cwd.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let rest = std::fs::read_to_string(&dotgit)
        .ok()?
        .trim()
        .strip_prefix("gitdir:")?
        .trim()
        .to_string();
    let dir = if Path::new(&rest).is_absolute() {
        PathBuf::from(rest)
    } else {
        cwd.join(rest)
    };
    let common = || -> Option<PathBuf> {
        let text = std::fs::read_to_string(dir.join("commondir")).ok()?;
        let text = text.trim();
        Some(if Path::new(text).is_absolute() {
            PathBuf::from(text)
        } else {
            dir.join(text)
        })
    };
    Some(common().unwrap_or(dir))
}

/// A comment-free view of one git config line. `#` and `;` start comments
/// outside double quotes; backslash escapes the next character inside quotes.
fn strip_git_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

fn config_unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Section name (lowercase) and subsection of a git config section header.
/// Both modern `[remote "name"]` and legacy `[remote.name]` spellings are
/// recognized; section and key names are case-insensitive in git.
fn section_parts(header: &str) -> (String, Option<String>) {
    let header = header.trim();
    let split = header
        .find(|c: char| c.is_whitespace())
        .unwrap_or(header.len());
    let (mut name, rest) = header.split_at(split);
    let rest = rest.trim_start();
    let mut subsection = None;
    if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
        subsection = Some(config_unescape(&rest[1..rest.len() - 1]));
    } else if let Some((base, sub)) = name.split_once('.') {
        name = base;
        subsection = Some(config_unescape(sub));
    }
    (name.to_ascii_lowercase(), subsection)
}

/// Remote names declared directly by the repo config, plus whether that
/// config delegates to includes or names keys the hardened fetch cannot
/// control. The text is parsed once so the remote list and risk decision
/// cannot disagree with one another.
fn repo_config(cwd: &Path) -> (Vec<String>, bool) {
    let Some(dir) = git_dir(cwd) else {
        return (Vec::new(), false);
    };
    let Ok(config) = std::fs::read_to_string(dir.join("config")) else {
        return (Vec::new(), false);
    };
    let mut remotes = Vec::new();
    let mut risky = false;
    let mut section = String::new();
    for raw in config.lines() {
        let line = strip_git_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let Some(end) = line.find(']') else {
                section.clear();
                continue;
            };
            let (name, subsection) = section_parts(&line[1..end]);
            if matches!(name.as_str(), "include" | "includeif") {
                risky = true;
            }
            if name == "remote" {
                if let Some(remote) = subsection {
                    remotes.push(remote);
                }
            }
            section = name;
            continue;
        }
        let key = line
            .split('=')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let in_section = match section.as_str() {
            "core" => key == "gitproxy",
            "gpg" => key == "program",
            "url" => key == "insteadof",
            "remote" => matches!(key.as_str(), "uploadpack" | "receivepack"),
            _ => false,
        };
        // Dotted keys are not modern config-file syntax, but treating them
        // as risky too keeps unusual/legacy spellings fail-closed.
        let dotted = key == "core.gitproxy"
            || key == "gpg.program"
            || (key.starts_with("url.") && key.ends_with(".insteadof"))
            || (key.starts_with("remote.")
                && (key.ends_with(".uploadpack") || key.ends_with(".receivepack")));
        risky |= in_section || dotted;
    }
    (remotes, risky)
}

/// `git fetch` executes no repository-defined code, but only if its target
/// is a remote the repo itself configured: a URL, `host:path`, local path
/// or refspec operand is rejected, as is any option outside a whitelist of
/// ones that cannot name a file or program. The argv it returns pins the
/// config keys (`core.sshCommand`, `core.gitProxy`, credential helpers,
/// signature verification, hooks) that configuration could set to run a
/// program or redirect where the fetch goes. A repo config that uses
/// includes, URL rewriting or helper/program keys is refused outright.
fn fetch_argv(rest: &[&str], cwd: &Path) -> Option<Vec<String>> {
    let (remotes, risky) = repo_config(cwd);
    if risky {
        return None;
    }
    let mut operands = Vec::new();
    for &a in rest {
        if is_flag(a) {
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
                return None;
            }
        } else {
            operands.push(a);
        }
    }
    match operands.as_slice() {
        [] => {}
        [name] if remotes.iter().any(|r| r == name) => {}
        _ => return None,
    }
    let mut argv: Vec<String> = [
        "git",
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.sshCommand=ssh",
        "-c",
        "core.gitProxy=",
        "-c",
        "fetch.verifySignatures=false",
        "-c",
        "gpg.program=",
        "-c",
        "credential.helper=",
        "-c",
        "protocol.allow=user",
        "-c",
        "protocol.file.allow=never",
        "-c",
        "protocol.ext.allow=never",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for name in &remotes {
        argv.push("-c".to_string());
        argv.push(format!("remote.{name}.uploadpack=git-upload-pack"));
    }
    argv.push("fetch".to_string());
    argv.extend(rest.iter().map(|s| s.to_string()));
    Some(argv)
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
    (matches!(words.first().map(String::as_str), Some("git"))
        && matches!(words.get(1).map(String::as_str), Some("fetch")))
    .then_some(words)
}

/// Whether `cmd` is one simple static `git fetch …` invocation.
pub(crate) fn is_simple_git_fetch(cmd: &str) -> bool {
    git_fetch_words(cmd).is_some()
}

/// The hardened command for a simple `git fetch …`, or None when its operands
/// or the repository config do not fit the fast-path policy.
pub(crate) fn hardened_git_fetch(cmd: &str, cwd: &Path) -> Option<String> {
    let words = git_fetch_words(cmd)?;
    let rest: Vec<&str> = words[2..].iter().map(String::as_str).collect();
    let argv = fetch_argv(&rest, cwd)?;
    Some(argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ro(cmd: &str) -> Option<String> {
        let dir = std::env::temp_dir();
        read_only(cmd, &dir, &[])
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
            assert!(
                known_reversible(cmd, &std::env::temp_dir(), &[]).is_some(),
                "{cmd}"
            );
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
        assert_eq!(
            ro("git diff --stat").unwrap(),
            "git --no-pager -c core.fsmonitor=false -c core.hooksPath=/dev/null -c log.showSignature=false diff --no-ext-diff --no-textconv --stat"
        );
        assert!(ro("git status | head -n 3")
            .unwrap()
            .ends_with("status | head -n 3"));
    }

    #[test]
    fn reversible_chains_for_auto_mode() {
        let dir = std::env::temp_dir();
        let ok = |cmd: &str| known_reversible(cmd, &dir, &[]).is_some();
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
        assert!(run.contains("fetch origin"), "{run}");
        assert!(
            run.contains("remote.origin.uploadpack=git-upload-pack"),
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
}
