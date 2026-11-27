//! Approval rules: what "always" grants for a call, and whether a granted
//! rule covers a later one. Path containment helpers live here too.
//!
//! "Always" grants a rule rather than a whole tool: `bash:<prefix>` for shell
//! commands (program plus subcommand, e.g. `bash:cargo test`), the tool name
//! for file writes (only inside the workspace) and for everything else.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// Programs whose arguments are themselves commands or code: a prefix rule
/// for them would allow anything, so "always" can't be scoped.
const WRAPPERS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ksh", "eval", "exec", "source", ".", "sudo", "doas",
    "su", "env", "xargs", "nohup", "time", "timeout", "nice", "watch", "command", "builtin", "ssh",
];
/// Interpreters: scoped only with a script or module word (`python script.py`).
const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "perl", "ruby", "deno", "php", "lua", "npx", "bunx",
];
/// Package runners whose `run`/`exec` subcommand takes a script name.
const RUNNERS: &[&str] = &[
    "npm", "pnpm", "yarn", "bun", "uv", "poetry", "pipenv", "pdm", "hatch",
];
/// Clients whose later arguments can start another transfer or change the
/// destination. A prefix grant would approve a different operation.
const NETWORK_CLIENTS: &[&str] = &[
    "curl", "wget", "aria2c", "scp", "rsync", "sftp", "nc", "ncat", "socat", "ftp", "rclone",
];

/// Whether a command chains, pipes, substitutes or redirects (or spans
/// lines). Glob, brace and tilde characters count as control too: a grant
/// for `git log` must not cover `git log '*' -o /tmp/out`, a brace
/// expansion or `~/`-expanded paths the user never saw.
fn has_control(cmd: &str) -> bool {
    cmd.contains('$')
        || cmd.chars().any(|c| {
            matches!(
                c,
                ';' | '&'
                    | '|'
                    | '`'
                    | '>'
                    | '<'
                    | '\n'
                    | '\r'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '~'
            )
        })
}

/// A plain command word: no flags, quotes, globs, variables or assignments.
fn plain_word(w: &str) -> bool {
    w.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && w.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/' | '@' | '+')
        })
}

/// A leading flag (`-la`, `--force`), not a lone `-` (often stdin).
fn is_flag(w: &str) -> bool {
    w.starts_with('-') && w.len() > 1
}

/// Last path component, so `./sh` and `bin/bash` match wrappers by name.
pub(crate) fn program_base(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

/// `Some(true)`: the next plain word is an operand and belongs in the grant.
/// `Some(false)`: a boolean flag, or a self-contained `--name=value`.
/// `None`: the option cannot be scoped (the grant would be once-only).
fn flag_operand(program: &str, flag: &str) -> Option<bool> {
    if let Some((name, value)) = flag.split_once('=') {
        if name.starts_with("--") && name.len() > 2 && plain_word(value) {
            return Some(false);
        }
        return None;
    }
    let valued = |flags: &[&str]| flags.contains(&flag).then_some(true);
    let boolean = |flags: &[&str]| flags.contains(&flag).then_some(false);
    match program_base(program) {
        "git" => valued(&[
            "-C",
            "-c",
            "--git-dir",
            "--work-tree",
            "--namespace",
            "--super-prefix",
            "--config-env",
        ])
        .or_else(|| {
            boolean(&[
                "--bare",
                "--no-pager",
                "--paginate",
                "--no-replace-objects",
                "--literal-pathspecs",
                "--glob-pathspecs",
                "--noglob-pathspecs",
                "--icase-pathspecs",
            ])
        }),
        "cargo" => valued(&[
            "--manifest-path",
            "-p",
            "--package",
            "--target",
            "--target-dir",
            "--features",
            "--jobs",
            "-j",
            "--color",
            "--config",
            "--profile",
            "--message-format",
            "--out-dir",
            "--artifact-dir",
            "-Z",
        ])
        .or_else(|| {
            boolean(&[
                "--release",
                "--offline",
                "--locked",
                "--frozen",
                "--all-features",
                "--no-default-features",
                "--workspace",
                "--all",
                "--lib",
                "--bins",
                "--tests",
                "--examples",
                "--benches",
                "--doc",
                "--quiet",
                "-q",
                "--verbose",
                "-v",
            ])
        }),
        "curl" => valued(&[
            "-o",
            "-d",
            "-H",
            "-X",
            "-u",
            "--url",
            "--output",
            "--data",
            "--header",
            "--request",
            "--user",
            "-A",
            "--user-agent",
            "-e",
            "--referer",
            "-b",
            "--cookie",
            "-F",
            "--form",
            "-T",
            "--upload-file",
            "--data-binary",
            "--data-raw",
            "-m",
            "--max-time",
            "--connect-timeout",
            "-w",
            "--write-out",
            "--proxy",
            "-x",
            "--cacert",
            "--cert",
            "--key",
        ])
        .or_else(|| {
            boolean(&[
                "-s",
                "-S",
                "-L",
                "-f",
                "-k",
                "-I",
                "-v",
                "-i",
                "-G",
                "--silent",
                "--show-error",
                "--location",
                "--fail",
                "--insecure",
                "--head",
                "--verbose",
                "--include",
                "--get",
                "--compressed",
            ])
        }),
        _ => None,
    }
}

/// The prefix "always" grants for a shell command: the program, known leading
/// options together with their operands (`curl -o file`), and the following
/// subcommand. Unknown options are not scoped; git's global options are never
/// scoped because they can replace the repository or its configuration.
/// Wrappers and interpreters are matched on the program name with any
/// directory stripped (`./sh`, `bin/bash`, `./python`).
pub fn bash_prefix(cmd: &str) -> Option<String> {
    if has_control(cmd) {
        return None;
    }
    let words: Vec<&str> = cmd.split_whitespace().collect();
    let program = *words.first()?;
    let base = program_base(program);
    if !plain_word(program.strip_prefix("./").unwrap_or(program))
        || WRAPPERS.contains(&base)
        || NETWORK_CLIENTS.contains(&base)
        || program.contains('=')
    {
        return None;
    }
    if INTERPRETERS.contains(&base) && words.get(1).is_some_and(|w| is_flag(w)) {
        return None;
    }
    let mut prefix = vec![program];
    let mut i = 1;
    while words.get(i).is_some_and(|w| is_flag(w)) {
        if base == "git" {
            return None;
        }
        match flag_operand(program, words[i]) {
            Some(true) => {
                let operand = words.get(i + 1).copied().filter(|w| plain_word(w))?;
                prefix.push(words[i]);
                prefix.push(operand);
                i += 2;
            }
            Some(false) => {
                prefix.push(words[i]);
                i += 1;
            }
            None => return None,
        }
    }
    if INTERPRETERS.contains(&base) {
        prefix.push(words.get(i).filter(|w| plain_word(w))?);
        return Some(prefix.join(" "));
    }
    if let Some(sub) = words.get(i) {
        if plain_word(sub) {
            prefix.push(sub);
            if RUNNERS.contains(&base) && matches!(*sub, "run" | "exec" | "x") {
                prefix.extend(words.get(i + 1).filter(|w| plain_word(w)));
            }
        } else {
            // A quoted, escaped, or otherwise unparsed operand must not fall
            // back to a grant of the bare program (`rm 'file'` is not `rm`).
            return None;
        }
    }
    Some(prefix.join(" "))
}

/// Whether `cmd` is covered by a granted prefix: same leading words, no
/// control operators, and for programs whose options can write files or
/// start programs no dangerous trailing flags (see [`tail_flags_ok`]).
pub fn bash_matches(prefix: &str, cmd: &str) -> bool {
    bash_matches_in(
        prefix,
        cmd,
        &std::env::current_dir().unwrap_or_default(),
        &[],
    )
}

/// Workspace-aware form of [`bash_matches`]. Package/build runner path
/// options must stay in the approved workspace roots even though running the
/// granted command inside this workspace is already understood to execute
/// repository-controlled build scripts and lifecycle scripts.
pub fn bash_matches_in(prefix: &str, cmd: &str, cwd: &Path, extra: &[PathBuf]) -> bool {
    let want: Vec<&str> = prefix.split_whitespace().collect();
    if want.is_empty() || has_control(cmd) {
        return false;
    }
    // Match the words the shell will see, not quote fragments. Operators are
    // already rejected by `has_control`, but requiring all-static words here
    // also fails closed for quoting/backslash forms the lexer does not model.
    let Some(words) = crate::command_effect::lex(cmd).and_then(|tokens| {
        tokens
            .into_iter()
            .map(|token| match token {
                crate::command_effect::Token::Word(w) if !w.dynamic => Some(w.text),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
    }) else {
        return false;
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    words.len() >= want.len()
        && words[..want.len()] == want[..]
        && tail_flags_ok_in(&want, &words[want.len()..], cwd, extra)
}

/// Every flag in `tail` admitted by `allowed` (consuming its value word),
/// and anything after `--` skipped as operands.
fn flags_ok(tail: &[&str], allowed: impl Fn(&str) -> Option<(bool, bool)>) -> bool {
    let mut i = 0;
    while i < tail.len() {
        let w = tail[i];
        if w == "--" {
            return true;
        }
        if is_flag(w) {
            let Some((takes, _)) = allowed(w) else {
                return false;
            };
            if takes {
                if tail.get(i + 1).is_none_or(|v| v.starts_with('-')) {
                    return false;
                }
                i += 1;
            }
        }
        i += 1;
    }
    true
}

/// Whether a git fetch flag and its operands are limited to a configured
/// remote name. This deliberately mirrors the hardened fast path: no URLs,
/// `host:path` targets, local paths, refspecs or upload-pack overrides.
fn git_fetch_tail_ok(rest: &[&str]) -> bool {
    fn digits(w: &str) -> bool {
        !w.is_empty() && w.len() <= 9 && w.bytes().all(|b| b.is_ascii_digit())
    }
    fn remote_name(w: &str) -> bool {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    }

    let mut operands = 0usize;
    let mut i = 0;
    while i < rest.len() {
        let w = rest[i];
        if w == "--" {
            for v in &rest[i + 1..] {
                operands += 1;
                if !remote_name(v) {
                    return false;
                }
            }
            return operands <= 1;
        }
        if is_flag(w) {
            if matches!(
                w,
                "--all"
                    | "--tags"
                    | "--no-tags"
                    | "-q"
                    | "--quiet"
                    | "-v"
                    | "--verbose"
                    | "--dry-run"
            ) {
                // Boolean, self-contained.
            } else if w.strip_prefix("--depth=").is_some_and(digits) {
                // Numeric depth, inline.
            } else if w == "--depth" {
                let Some(value) = rest.get(i + 1) else {
                    return false;
                };
                if !digits(value) {
                    return false;
                }
                i += 1;
            } else {
                return false;
            }
        } else {
            operands += 1;
            if !remote_name(w) {
                return false;
            }
        }
        i += 1;
    }
    operands <= 1
}

/// Read-only-capable git subcommands a `bash:git…` grant may cover. Every
/// other subcommand falls back to asking: git's write/config/hook surface is
/// too large for a denylist. Global options before the subcommand are never
/// covered either — `-c`, `--git-dir` and `-C` can replace the repository or
/// its configuration wholesale.
const GIT_GRANT_SUBS: &[&str] = &[
    "status",
    "ls-files",
    "rev-parse",
    "diff",
    "log",
    "show",
    "branch",
    "remote",
    "worktree",
    "fetch",
];

fn git_tail_ok(want: &[&str], tail: &[&str]) -> bool {
    // The grant may end at `git` or at the subcommand; inspect the complete
    // invocation so an unsafe word in either part fails closed.
    let mut all: Vec<&str> = want.to_vec();
    all.extend_from_slice(tail);
    if all.len() == 1 {
        return true;
    }
    let sub = all[1];
    if is_flag(sub) || !GIT_GRANT_SUBS.contains(&sub) {
        return false;
    }
    let rest = &all[2..];
    if sub == "fetch" {
        return git_fetch_tail_ok(rest);
    }
    let Some(ops) = crate::command_effect::git_operands(sub, rest) else {
        return false;
    };
    match sub {
        // Bare operands create or delete branches. Listing forms are read-only;
        // a pattern after `--list` is still just a filter.
        "branch" => {
            ops.is_empty()
                || rest.iter().any(|a| {
                    matches!(
                        a.split('=').next().unwrap_or(a),
                        "--list"
                            | "--merged"
                            | "--no-merged"
                            | "--contains"
                            | "--no-contains"
                            | "--points-at"
                    )
                })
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
        _ => true,
    }
}

/// Scan one substitution field up to an unescaped delimiter.
fn sed_scan_field(bytes: &[u8], i: &mut usize, delimiter: u8, allow_empty: bool) -> bool {
    let start = *i;
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                if *i + 1 >= bytes.len() {
                    return false;
                }
                *i += 2;
            }
            b if b == delimiter => return allow_empty || *i > start,
            _ => *i += 1,
        }
    }
    false
}

fn sed_address(bytes: &[u8], i: &mut usize) -> bool {
    if *i >= bytes.len() {
        return false;
    }
    if bytes[*i].is_ascii_digit() {
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        return true;
    }
    if bytes[*i] == b'$' {
        *i += 1;
        return true;
    }
    if bytes[*i] == b'/' {
        *i += 1;
        if !sed_scan_field(bytes, i, b'/', false) {
            return false;
        }
        *i += 1;
        return true;
    }
    false
}

fn sed_blanks(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t') {
        *i += 1;
    }
}

/// A deliberately small sed grammar: line or regex addresses (optionally a
/// range and `!`) followed by `p` or `d`, or `s/…/…/[gip0-9]*`. Since every
/// command must be in that grammar, separators cannot smuggle in `e`, `r`,
/// `w` or their uppercase forms; those letters remain harmless when they are
/// part of a substitution pattern or replacement.
fn sed_script_safe(script: &str) -> bool {
    let bytes = script.as_bytes();
    let mut i = 0usize;
    sed_blanks(bytes, &mut i);
    if i == bytes.len() {
        return false;
    }
    loop {
        if sed_address(bytes, &mut i) {
            sed_blanks(bytes, &mut i);
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
                if !sed_address(bytes, &mut i) {
                    return false;
                }
            }
        }
        sed_blanks(bytes, &mut i);
        if i < bytes.len() && bytes[i] == b'!' {
            i += 1;
            sed_blanks(bytes, &mut i);
        }
        if i >= bytes.len() {
            return false;
        }
        match bytes[i] {
            b'p' | b'd' => i += 1,
            b's' => {
                i += 1;
                if i >= bytes.len() || bytes[i] != b'/' {
                    return false;
                }
                i += 1;
                if !sed_scan_field(bytes, &mut i, b'/', false) {
                    return false;
                }
                i += 1;
                if !sed_scan_field(bytes, &mut i, b'/', true) {
                    return false;
                }
                i += 1;
                while i < bytes.len()
                    && (bytes[i].is_ascii_digit() || matches!(bytes[i], b'g' | b'i' | b'p'))
                {
                    i += 1;
                }
            }
            _ => return false,
        }
        sed_blanks(bytes, &mut i);
        if i == bytes.len() {
            return true;
        }
        if !matches!(bytes[i], b';' | b'\n') {
            return false;
        }
        while i < bytes.len() && matches!(bytes[i], b';' | b'\n' | b' ' | b'\t') {
            i += 1;
        }
        if i == bytes.len() {
            return true;
        }
    }
}

/// `sed` can write in place (`-i`), read script files (`-f`) and run commands
/// from scripts. The allowlist therefore has no file or script-loading flags;
/// only self-contained output/regex flags plus `-e`/`--expression` remain,
/// and every script must fit [`sed_script_safe`].
fn sed_invocation_ok(words: &[&str]) -> bool {
    let mut scripts: Vec<&str> = Vec::new();
    let mut operands: Vec<&str> = Vec::new();
    let mut past_dd = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if past_dd {
            operands.push(w);
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "quiet" | "silent" | "regexp-extended" | "separate" | "unbuffered"
                | "null-data" | "posix" | "binary" | "sandbox" => {
                    if value.is_some() {
                        return false;
                    }
                }
                "expression" => {
                    if let Some(v) = value {
                        scripts.push(v);
                    } else {
                        let Some(&v) = words.get(i + 1) else {
                            return false;
                        };
                        scripts.push(v);
                        i += 1;
                    }
                }
                _ => return false,
            }
        } else if is_flag(w) {
            let bytes = w.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'n' | b'r' | b'E' | b's' | b'u' | b'z' | b'b' => j += 1,
                    b'e' => {
                        if j + 1 < bytes.len() {
                            scripts.push(&w[j + 1..]);
                        } else {
                            let Some(&v) = words.get(i + 1) else {
                                return false;
                            };
                            scripts.push(v);
                            i += 1;
                        }
                        j = bytes.len();
                    }
                    _ => return false,
                }
            }
        } else {
            operands.push(w);
        }
        i += 1;
    }
    if scripts.is_empty() {
        operands.first().is_some_and(|s| sed_script_safe(s))
    } else {
        scripts.iter().all(|s| sed_script_safe(s))
    }
}

/// `awk` programs are allowed only when they cannot spawn commands, use
/// coprocesses, redirect output or load extensions. The string check is
/// deliberately over-broad: even a mention in a string literal rejects the
/// program, and anything nuanced falls back to asking.
fn awk_script_safe(script: &str) -> bool {
    !["system", "getline", "|", ">", "@", "close", "fflush"]
        .iter()
        .any(|bad| script.contains(bad))
}

/// Only field separator and variable-assignment options are in awk's grant
/// allowlist. In particular `-f` (program file), `-i` (inplace/include in
/// gawk-compatible implementations) and `-E` (execute/debug forms) are absent.
fn awk_invocation_ok(words: &[&str]) -> bool {
    let mut program: Option<&str> = None;
    let mut past_dd = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if past_dd {
            if program.is_none() {
                program = Some(w);
            }
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "field-separator" | "assign" => {
                    if value.is_none() {
                        if words.get(i + 1).is_none() {
                            return false;
                        }
                        i += 1;
                    }
                }
                "posix" | "traditional" | "lint" => {
                    if value.is_some() {
                        return false;
                    }
                }
                _ => return false,
            }
        } else if is_flag(w) {
            let bytes = w.as_bytes();
            if !matches!(bytes.get(1), Some(b'F' | b'v')) {
                return false;
            }
            if bytes.len() == 2 {
                if words.get(i + 1).is_none() {
                    return false;
                }
                i += 1;
            }
        } else if program.is_none() {
            program = Some(w);
        }
        i += 1;
    }
    program.is_some_and(awk_script_safe)
}

fn tar_mode(mode: &mut Option<u8>, new: u8) -> bool {
    match *mode {
        None => {
            *mode = Some(new);
            true
        }
        Some(old) => old == new,
    }
}

/// Tar is covered only for listing or extraction to stdout. That excludes
/// archive creation and filesystem extraction entirely, as well as dashless
/// old-style keys (`tar xI …`) and every program-writing option.
fn tar_invocation_ok(words: &[&str]) -> bool {
    let mut mode: Option<u8> = None;
    let mut stdout = false;
    let mut past_dd = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if past_dd {
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "list" => {
                    if value.is_some() || !tar_mode(&mut mode, b't') {
                        return false;
                    }
                }
                "extract" | "get" => {
                    if value.is_some() || !tar_mode(&mut mode, b'x') {
                        return false;
                    }
                }
                "to-stdout" => {
                    if value.is_some() {
                        return false;
                    }
                    stdout = true;
                }
                "file" => {
                    if let Some(v) = value {
                        if v.is_empty() {
                            return false;
                        }
                    } else {
                        if words.get(i + 1).is_none() {
                            return false;
                        }
                        i += 1;
                    }
                }
                "verbose"
                | "gzip"
                | "bzip2"
                | "xz"
                | "no-same-owner"
                | "no-same-permissions"
                | "numeric-owner" => {
                    if value.is_some() {
                        return false;
                    }
                }
                _ => return false,
            }
        } else if is_flag(w) {
            let bytes = w.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b't' => {
                        if !tar_mode(&mut mode, b't') {
                            return false;
                        }
                        j += 1;
                    }
                    b'x' => {
                        if !tar_mode(&mut mode, b'x') {
                            return false;
                        }
                        j += 1;
                    }
                    b'O' => {
                        stdout = true;
                        j += 1;
                    }
                    b'z' | b'j' | b'J' | b'v' => j += 1,
                    b'f' => {
                        if j + 1 == bytes.len() {
                            if words.get(i + 1).is_none() {
                                return false;
                            }
                            i += 1;
                        }
                        j = bytes.len();
                    }
                    _ => return false,
                }
            }
        } else if mode.is_none() {
            // The first bare word in old-style tar syntax is a key bundle,
            // not an operand. Requiring a dashed operation rejects `tar xI`.
            return false;
        }
        i += 1;
    }
    mode == Some(b't') || (mode == Some(b'x') && stdout)
}

/// Find's allowlist contains only tests, comparisons and printing. Every
/// exec/delete/write predicate (`-exec`, `-delete`, `-fprintf`, …) is absent
/// by construction rather than matched by a denylist.
fn find_invocation_ok(words: &[&str]) -> bool {
    const VALUES: &[&str] = &[
        "-name",
        "-iname",
        "-path",
        "-ipath",
        "-regex",
        "-iregex",
        "-regextype",
        "-type",
        "-perm",
        "-user",
        "-group",
        "-size",
        "-mtime",
        "-mmin",
        "-atime",
        "-amin",
        "-ctime",
        "-cmin",
        "-newer",
        "-anewer",
        "-cnewer",
        "-maxdepth",
        "-mindepth",
        "-used",
    ];
    const BOOLS: &[&str] = &[
        "-H",
        "-L",
        "-P",
        "-print",
        "-print0",
        "-prune",
        "-quit",
        "-empty",
        "-depth",
        "-xdev",
        "-mount",
        "-nogroup",
        "-nouser",
        "-true",
        "-false",
        "-readable",
        "-writable",
        "-executable",
        "-not",
        "-and",
        "-or",
        "-a",
        "-o",
        "!",
    ];
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if VALUES.contains(&w) {
            if words.get(i + 1).is_none() {
                return false;
            }
            i += 2;
            continue;
        }
        if BOOLS.contains(&w) || matches!(w, "(" | ")") || !is_flag(w) {
            i += 1;
            continue;
        }
        return false;
    }
    true
}

/// Sort is read-only only without output files, alternate temporary dirs,
/// input-file lists or a compression program. Its allowlist is the common
/// ordering/selecting flags and nothing else.
fn sort_invocation_ok(words: &[&str]) -> bool {
    let mut past_dd = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if past_dd || !is_flag(w) {
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "ignore-leading-blanks"
                | "check"
                | "check-quiet"
                | "dictionary-order"
                | "ignore-case"
                | "general-numeric-sort"
                | "human-numeric-sort"
                | "ignore-nonprinting"
                | "month-sort"
                | "merge"
                | "numeric-sort"
                | "random-sort"
                | "reverse"
                | "stable"
                | "unique"
                | "zero-terminated"
                | "version-sort" => {
                    if value.is_some() {
                        return false;
                    }
                }
                "key" | "field-separator" => {
                    if value.is_none() {
                        if words.get(i + 1).is_none() {
                            return false;
                        }
                        i += 1;
                    }
                }
                _ => return false,
            }
        } else {
            let bytes = w.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'b' | b'c' | b'C' | b'd' | b'f' | b'g' | b'h' | b'i' | b'M' | b'm' | b'n'
                    | b'R' | b'r' | b's' | b'u' | b'z' | b'V' => j += 1,
                    b'k' | b't' => {
                        if j + 1 == bytes.len() {
                            if words.get(i + 1).is_none() {
                                return false;
                            }
                            i += 1;
                        }
                        j = bytes.len();
                    }
                    _ => return false,
                }
            }
        }
        i += 1;
    }
    true
}

/// Make already executes repository code; the grant review only keeps its
/// argv from widening that execution to a different makefile, directory or
/// evaluated makefile text.
fn make_invocation_ok(words: &[&str]) -> bool {
    let mut past_dd = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if past_dd || !is_flag(w) {
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            match name {
                "always-make"
                | "keep-going"
                | "just-print"
                | "dry-run"
                | "recon"
                | "question"
                | "silent"
                | "quiet"
                | "ignore-errors"
                | "print-directory"
                | "no-print-directory"
                | "warn-undefined-variables"
                | "help"
                | "version" => {
                    if value.is_some() {
                        return false;
                    }
                }
                "jobs" => {
                    if value.is_some_and(|v| v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()))
                    {
                        return false;
                    }
                }
                _ => return false,
            }
        } else {
            let bytes = w.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                match bytes[j] {
                    b'B' | b'k' | b'n' | b'q' | b's' | b'i' | b'w' => j += 1,
                    b'j' => {
                        if j + 1 < bytes.len() && !bytes[j + 1..].iter().all(u8::is_ascii_digit) {
                            return false;
                        }
                        j = bytes.len();
                    }
                    _ => return false,
                }
            }
        }
        i += 1;
    }
    true
}

#[derive(Clone, Copy)]
struct FileCommandSpec {
    long_bool: &'static [&'static str],
    long_value: &'static [&'static str],
    long_path: &'static [&'static str],
    short_bool: &'static [u8],
    short_value: &'static [u8],
    short_path: &'static [u8],
}

fn file_command_spec(base: &str) -> Option<FileCommandSpec> {
    Some(match base {
        "cp" => FileCommandSpec {
            long_bool: &[
                "archive",
                "copy-contents",
                "dereference",
                "force",
                "interactive",
                "link",
                "no-clobber",
                "no-dereference",
                "parents",
                "recursive",
                "remove-destination",
                "strip-trailing-slashes",
                "symbolic-link",
                "update",
                "verbose",
                "one-file-system",
            ],
            long_value: &[],
            long_path: &["target-directory"],
            short_bool: b"abdfilnprRsuvxPLH",
            short_value: b"",
            short_path: b"t",
        },
        "mv" => FileCommandSpec {
            long_bool: &[
                "force",
                "interactive",
                "no-clobber",
                "strip-trailing-slashes",
                "update",
                "verbose",
            ],
            long_value: &[],
            long_path: &["target-directory"],
            short_bool: b"bfinuvZ",
            short_value: b"",
            short_path: b"t",
        },
        "ln" => FileCommandSpec {
            long_bool: &[
                "force",
                "interactive",
                "logical",
                "no-dereference",
                "physical",
                "relative",
                "symbolic",
                "verbose",
            ],
            long_value: &[],
            long_path: &["target-directory"],
            short_bool: b"bfiLnPrsv",
            short_value: b"",
            short_path: b"t",
        },
        "install" => FileCommandSpec {
            long_bool: &[
                "compare",
                "directory",
                "preserve-timestamps",
                "strip",
                "verbose",
            ],
            long_value: &["group", "mode", "owner"],
            long_path: &["target-directory"],
            short_bool: b"bCcDdpTvZ",
            short_value: b"gmo",
            short_path: b"t",
        },
        "rm" => FileCommandSpec {
            long_bool: &[
                "dir",
                "force",
                "interactive",
                "one-file-system",
                "no-preserve-root",
                "preserve-root",
                "recursive",
                "verbose",
            ],
            long_value: &[],
            long_path: &[],
            short_bool: b"dfiIrRv",
            short_value: b"",
            short_path: b"",
        },
        "touch" => FileCommandSpec {
            long_bool: &["no-create", "no-dereference"],
            long_value: &["date", "time"],
            long_path: &["reference"],
            short_bool: b"achm",
            short_value: b"dt",
            short_path: b"r",
        },
        "mkdir" => FileCommandSpec {
            long_bool: &["parents", "verbose"],
            long_value: &["mode"],
            long_path: &[],
            short_bool: b"pvZ",
            short_value: b"m",
            short_path: b"",
        },
        "rmdir" => FileCommandSpec {
            long_bool: &["ignore-fail-on-non-empty", "parents", "verbose"],
            long_value: &[],
            long_path: &[],
            short_bool: b"pv",
            short_value: b"",
            short_path: b"",
        },
        "chmod" => FileCommandSpec {
            long_bool: &[
                "changes",
                "dereference",
                "no-preserve-root",
                "preserve-root",
                "quiet",
                "recursive",
                "silent",
                "verbose",
            ],
            long_value: &[],
            long_path: &["reference"],
            short_bool: b"Rcfhv",
            short_value: b"",
            short_path: b"",
        },
        "chown" | "chgrp" => FileCommandSpec {
            long_bool: &[
                "changes",
                "dereference",
                "no-dereference",
                "no-preserve-root",
                "preserve-root",
                "quiet",
                "recursive",
                "silent",
                "verbose",
            ],
            long_value: &["from"],
            long_path: &["reference"],
            short_bool: b"RcfhvLHP",
            short_value: b"",
            short_path: b"",
        },
        "tee" => FileCommandSpec {
            long_bool: &["append", "ignore-interrupts"],
            long_value: &[],
            long_path: &[],
            short_bool: b"aip",
            short_value: b"",
            short_path: b"",
        },
        "truncate" => FileCommandSpec {
            long_bool: &["no-create"],
            long_value: &["size"],
            long_path: &["reference"],
            short_bool: b"c",
            short_value: b"s",
            short_path: b"r",
        },
        "mkfifo" | "mknod" => FileCommandSpec {
            long_bool: &[],
            long_value: &["mode"],
            long_path: &[],
            short_bool: b"Z",
            short_value: b"m",
            short_path: b"",
        },
        "mktemp" => FileCommandSpec {
            long_bool: &["quiet", "dry-run"],
            long_value: &[],
            long_path: &["tmpdir"],
            short_bool: b"qu",
            short_value: b"",
            short_path: b"p",
        },
        "unzip" => FileCommandSpec {
            long_bool: &["help", "license", "version"],
            long_value: &[],
            long_path: &[],
            short_bool: b"ZltpcfunoqjDKMCvx",
            short_value: b"",
            short_path: b"d",
        },
        "zip" => FileCommandSpec {
            long_bool: &[],
            long_value: &[],
            long_path: &[],
            short_bool: b"qrud9",
            short_value: b"P",
            short_path: b"",
        },
        _ => return None,
    })
}

fn normalize_operand_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn push_operand_component(out: &mut PathBuf, component: Component<'_>) {
    match component {
        Component::CurDir => {}
        Component::ParentDir => {
            out.pop();
        }
        other => out.push(other.as_os_str()),
    }
}

fn resolve_operand_target(cwd: &Path, path: &str) -> Option<PathBuf> {
    let full = lexical(cwd, path)?;
    let mut current = normalize_operand_path(&full);
    for _ in 0..64 {
        let redirected = {
            let components: Vec<_> = current.components().collect();
            let mut resolved = PathBuf::new();
            let mut redirect = None;
            for (index, component) in components.iter().copied().enumerate() {
                push_operand_component(&mut resolved, component);
                if matches!(component, Component::RootDir | Component::Prefix(_)) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(&resolved) else {
                    continue;
                };
                if !meta.file_type().is_symlink() {
                    continue;
                }
                let target = std::fs::read_link(&resolved).ok()?;
                let mut next = if target.is_absolute() {
                    normalize_operand_path(&target)
                } else {
                    normalize_operand_path(
                        &resolved
                            .parent()
                            .unwrap_or_else(|| Path::new(""))
                            .join(&target),
                    )
                };
                for rest in &components[index + 1..] {
                    push_operand_component(&mut next, *rest);
                }
                redirect = Some(next);
                break;
            }
            redirect
        };
        let Some(next) = redirected else {
            return Some(current);
        };
        if next == current {
            return None;
        }
        current = next;
    }
    None
}

fn write_operand_ok(path: &str, cwd: &Path, extra: &[PathBuf]) -> bool {
    if path.is_empty() {
        return false;
    }
    let Some(full) = lexical(cwd, path) else {
        return false;
    };
    let Some(resolved) = resolve_operand_target(cwd, path) else {
        return false;
    };
    for root in std::iter::once(cwd).chain(extra.iter().map(PathBuf::as_path)) {
        if !covers(root, &full) || !covers(root, &resolved) {
            continue;
        }
        for candidate in [&full, &resolved] {
            let text = candidate.to_string_lossy();
            if crate::git_repo::is_repo_metadata_path(root, &text) || str_under_sink(&text, root) {
                return false;
            }
        }
        return true;
    }
    false
}

fn file_command_invocation_ok(
    words: &[&str],
    spec: FileCommandSpec,
    cwd: &Path,
    extra: &[PathBuf],
) -> bool {
    let mut past_dd = false;
    let mut i = 1;
    while i < words.len() {
        let w = words[i];
        if past_dd {
            if !write_operand_ok(w, cwd, extra) {
                return false;
            }
            i += 1;
            continue;
        }
        if w == "--" {
            past_dd = true;
            i += 1;
            continue;
        }
        if let Some(long) = w.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            if spec.long_bool.contains(&name) {
                if attached.is_some() {
                    return false;
                }
            } else if spec.long_value.contains(&name) || spec.long_path.contains(&name) {
                let value = if let Some(value) = attached {
                    value
                } else {
                    let Some(value) = words.get(i + 1) else {
                        return false;
                    };
                    i += 1;
                    value
                };
                if spec.long_path.contains(&name) && !write_operand_ok(value, cwd, extra) {
                    return false;
                }
            } else {
                return false;
            }
        } else if is_flag(w) {
            let bytes = w.as_bytes();
            let mut j = 1;
            while j < bytes.len() {
                let option = bytes[j];
                if spec.short_bool.contains(&option) {
                    j += 1;
                    continue;
                }
                if spec.short_value.contains(&option) || spec.short_path.contains(&option) {
                    let value = if j + 1 < bytes.len() {
                        &w[j + 1..]
                    } else {
                        let Some(value) = words.get(i + 1) else {
                            return false;
                        };
                        i += 1;
                        value
                    };
                    if spec.short_path.contains(&option) && !write_operand_ok(value, cwd, extra) {
                        return false;
                    }
                    j = bytes.len();
                    continue;
                }
                return false;
            }
        } else if !write_operand_ok(w, cwd, extra) {
            return false;
        }
        i += 1;
    }
    true
}

fn rsync_remote_operand(w: &str) -> bool {
    if is_flag(w) || w == "--" {
        return false;
    }
    w.contains("::")
        || w.starts_with("rsync://")
        || w.split_once(':')
            .is_some_and(|(host, _)| !host.is_empty() && !host.contains('/'))
}

fn rsync_invocation_ok(words: &[&str], cwd: &Path, extra: &[PathBuf]) -> bool {
    if words[1..].iter().any(|w| rsync_remote_operand(w)) {
        return false;
    }
    file_command_invocation_ok(
        words,
        FileCommandSpec {
            long_bool: &[
                "archive",
                "acls",
                "backup",
                "checksum",
                "copy-links",
                "copy-unsafe-links",
                "delete",
                "dry-run",
                "existing",
                "executability",
                "hard-links",
                "human-readable",
                "ignore-existing",
                "inplace",
                "itemize-changes",
                "links",
                "one-file-system",
                "owner",
                "partial",
                "perms",
                "progress",
                "quiet",
                "recursive",
                "relative",
                "safe-links",
                "sparse",
                "times",
                "update",
                "verbose",
                "whole-file",
                "xattrs",
            ],
            long_value: &[
                "bwlimit",
                "compress-level",
                "contimeout",
                "exclude",
                "include",
                "max-size",
                "min-size",
                "out-format",
                "protocol",
                "timeout",
            ],
            long_path: &[
                "backup-dir",
                "compare-dest",
                "copy-dest",
                "exclude-from",
                "files-from",
                "include-from",
                "link-dest",
                "log-file",
                "partial-dir",
                "temp-dir",
            ],
            short_bool: b"aAbcdDEghHiIkKlLnNoOpPqrRSstuvwxXz",
            short_value: b"",
            short_path: b"T",
        },
        cwd,
        extra,
    )
}

fn dd_invocation_ok(words: &[&str], cwd: &Path, extra: &[PathBuf]) -> bool {
    const KEYS: &[&str] = &[
        "bs", "cbs", "conv", "count", "ibs", "iflag", "obs", "oflag", "seek", "skip", "status",
    ];
    for w in &words[1..] {
        if is_flag(w) {
            return false;
        }
        let Some((key, value)) = w.split_once('=') else {
            return false;
        };
        if matches!(key, "if" | "of") {
            if !write_operand_ok(value, cwd, extra) {
                return false;
            }
        } else if !KEYS.contains(&key) || value.is_empty() {
            return false;
        }
    }
    true
}

/// Interpreter grants are scoped to a script word. A bare-program grant would
/// cover inline evaluation (`-e`, `-c`, module loaders), so it never matches;
/// eval/module flags are rejected conservatively even when they appear later.
fn interpreter_tail_ok(program: &str, want: &[&str], tail: &[&str]) -> bool {
    fn eval_flag(program: &str, flag: &str) -> bool {
        if !is_flag(flag) {
            return false;
        }
        let short_has = |c: char| {
            flag.strip_prefix('-')
                .is_some_and(|rest| !rest.starts_with('-') && rest.contains(c))
        };
        match program {
            "python" | "python3" => short_has('c') || short_has('m'),
            "perl" => short_has('e') || short_has('E') || short_has('m') || short_has('M'),
            "ruby" => short_has('e') || short_has('r'),
            "node" => {
                short_has('e')
                    || short_has('p')
                    || short_has('r')
                    || matches!(
                        flag,
                        "--eval" | "--print" | "--require" | "--import" | "--experimental-loader"
                    )
                    || flag.starts_with("--eval=")
                    || flag.starts_with("--print=")
                    || flag.starts_with("--require=")
                    || flag.starts_with("--import=")
                    || flag.starts_with("--experimental-loader=")
            }
            "php" => short_has('r'),
            "lua" => short_has('e'),
            _ => false,
        }
    }
    want.len() >= 2
        && !want[1..]
            .iter()
            .copied()
            .chain(tail.iter().copied())
            .any(|w| eval_flag(program, w))
}

fn path_in_roots(cwd: &Path, extra: &[PathBuf], value: &str) -> bool {
    inside(cwd, value) || extra.iter().any(|root| inside(root, value))
}

fn scoped_path_value<'a>(w: &'a str, name: &str) -> Option<&'a str> {
    w.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))
}

/// Cargo tails use an allowlist because cargo config flags can replace the
/// compiler, runner, build script environment, config includes or output
/// root. `--` ends cargo option parsing; everything after it is the test or
/// program's own arguments.
fn cargo_tail_ok(want: &[&str], tail: &[&str], cwd: &Path, extra: &[PathBuf]) -> bool {
    let mut all: Vec<&str> = want.to_vec();
    all.extend_from_slice(tail);
    const VALUES: &[&str] = &[
        "--manifest-path",
        "-p",
        "--package",
        "--target",
        "--features",
        "--jobs",
        "-j",
        "--color",
        "--profile",
        "--message-format",
        "--bin",
        "--test",
        "--bench",
        "--example",
    ];
    const BOOLS: &[&str] = &[
        "--release",
        "--offline",
        "--locked",
        "--frozen",
        "--all-features",
        "--no-default-features",
        "--workspace",
        "--all",
        "--lib",
        "--bins",
        "--tests",
        "--examples",
        "--benches",
        "--doc",
        "--quiet",
        "-q",
        "--verbose",
        "-v",
        "--no-run",
        "--no-fail-fast",
    ];
    let mut i = 1;
    while i < all.len() {
        let w = all[i];
        if w == "--" {
            return true;
        }
        if !is_flag(w) {
            i += 1;
            continue;
        }
        if w == "--manifest-path" {
            let Some(value) = all.get(i + 1) else {
                return false;
            };
            if !path_in_roots(cwd, extra, value) {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(value) = scoped_path_value(w, "--manifest-path") {
            if !path_in_roots(cwd, extra, value) {
                return false;
            }
            i += 1;
            continue;
        }
        if w == "--config"
            || w.starts_with("--config=")
            || w == "-Z"
            || w.starts_with("-Z")
            || w == "--target-dir"
            || w.starts_with("--target-dir=")
        {
            return false;
        }
        if VALUES.contains(&w) {
            if all.get(i + 1).is_none() {
                return false;
            }
            i += 2;
            continue;
        }
        if BOOLS.contains(&w)
            || VALUES
                .iter()
                .any(|v| w.strip_prefix(v).is_some_and(|rest| rest.starts_with('=')))
        {
            i += 1;
            continue;
        }
        return false;
    }
    true
}

/// Package-runner flags are npm config as much as CLI options: a long
/// `--key=value` before the script separator can rewrite config, the shell a
/// lifecycle script uses, or even node itself. Only a small set of behavior
/// flags is therefore covered by a saved grant.
fn package_runner_tail_ok(
    base: &str,
    want: &[&str],
    tail: &[&str],
    cwd: &Path,
    extra: &[PathBuf],
) -> bool {
    let mut all: Vec<&str> = want.to_vec();
    all.extend_from_slice(tail);
    const BOOLS: &[&str] = &[
        "--silent",
        "--quiet",
        "--verbose",
        "--if-present",
        "--workspace",
        "--workspaces",
        "--foreground-scripts",
        "--ignore-scripts",
        "--production",
        "--frozen-lockfile",
        "--offline",
    ];
    const VALUES: &[&str] = &["--workspace", "--filter", "--cwd"];
    let mut i = 1;
    while i < all.len() {
        let w = all[i];
        if w == "--" {
            return true;
        }
        if !is_flag(w) {
            i += 1;
            continue;
        }
        let name = w.split('=').next().unwrap_or(w);
        // These either name a program/config file directly or are npm's
        // generic config channel. Reject them for every runner; flags not
        // valid for one runner merely make its grant narrower.
        if matches!(
            name,
            "--script-shell"
                | "--userconfig"
                | "--globalconfig"
                | "--projectconfig"
                | "--node-options"
                | "--config"
                | "--use-node"
                | "--shell"
        ) {
            return false;
        }
        if matches!(name, "--prefix" | "--cwd") || w == "-C" {
            let value = if w.contains('=') {
                w.split_once('=').map(|(_, v)| v)
            } else {
                all.get(i + 1).copied()
            };
            let Some(value) = value else {
                return false;
            };
            if !path_in_roots(cwd, extra, value) {
                return false;
            }
            i += if w.contains('=') { 1 } else { 2 };
            continue;
        }
        if BOOLS.contains(&name) && !w.contains('=') {
            i += 1;
            continue;
        }
        if VALUES.contains(&name) {
            if w.contains('=') {
                i += 1;
            } else if all.get(i + 1).is_some() {
                i += 2;
            } else {
                return false;
            }
            continue;
        }
        // npm accepts arbitrary `--config-key=value`; pnpm/yarn/bun/uv and
        // the Python runners all have their own loaders. Unknown long flags
        // are outside a durable grant.
        if w.starts_with("--") {
            return false;
        }
        // Short option bundling differs too much between the runners to be
        // modeled safely. `-q`/`-s` are common booleans; everything else asks.
        if !matches!(w, "-q" | "-s") {
            return false;
        }
        i += 1;
    }
    let _ = base;
    true
}

/// Whether the words a `bash:` grant leaves unscoped stay within what the
/// granted prefix suggests. Programs whose options or operands can write
/// files or start programs use explicit per-program allowlists; unknown or
/// unmodelled forms fall back to asking.
fn tail_flags_ok_in(want: &[&str], tail: &[&str], cwd: &Path, extra: &[PathBuf]) -> bool {
    let mut all: Vec<&str> = want.to_vec();
    all.extend_from_slice(tail);
    match program_base(want[0]) {
        "git" => git_tail_ok(want, tail),
        "cargo" => cargo_tail_ok(want, tail, cwd, extra),
        "grep" => flags_ok(tail, |f| crate::command_effect::search_flag(false, f)),
        "rg" => flags_ok(tail, |f| crate::command_effect::search_flag(true, f)),
        "find" => find_invocation_ok(&all),
        "sort" => sort_invocation_ok(&all),
        "sed" => sed_invocation_ok(&all),
        "awk" | "gawk" | "mawk" => awk_invocation_ok(&all),
        "tar" => tar_invocation_ok(&all),
        "make" => make_invocation_ok(&all),
        "dd" => dd_invocation_ok(&all, cwd, extra),
        "rsync" => rsync_invocation_ok(&all, cwd, extra),
        "cpio" | "7z" | "7za" | "7zr" | "patch" | "ed" | "ex" => false,
        base @ ("cp" | "mv" | "ln" | "install" | "rm" | "touch" | "mkdir" | "rmdir" | "chmod"
        | "chown" | "chgrp" | "tee" | "truncate" | "mkfifo" | "mknod" | "mktemp"
        | "unzip" | "zip") => file_command_spec(base)
            .is_some_and(|spec| file_command_invocation_ok(&all, spec, cwd, extra)),
        // Wrapper programs execute their positional tail. No tail allowlist
        // can make a broad grant for one meaningful, so they always ask.
        "env" | "xargs" => false,
        base if RUNNERS.contains(&base) => package_runner_tail_ok(base, want, tail, cwd, extra),
        base if INTERPRETERS.contains(&base) => interpreter_tail_ok(base, want, tail),
        _ => true,
    }
}

/// A builtin tool by name, for effect queries independent of the session's
/// live registry. Session tools (MCP, extensions) classify as "other",
/// matching the fixed lists this replaces.
pub(crate) fn builtin_tool(name: &str) -> Option<&'static dyn crate::tools::Tool> {
    static R: std::sync::OnceLock<crate::tools::Registry> = std::sync::OnceLock::new();
    R.get_or_init(crate::tools::Registry::all_builtin).get(name)
}

/// Whether `tool` writes exactly the files its arguments name (write_file,
/// edit_file, and apply_patch with the files of its patch), by its static
/// kind ([`crate::tools::ToolKind::FileWrite`]). Path rules (`edit:…`) and
/// grants for such calls scope to those files.
pub(crate) fn is_file_tool(tool: &str) -> bool {
    builtin_tool(tool).is_some_and(|t| t.kind() == crate::tools::ToolKind::FileWrite)
}

/// A subagent call's mode as its grant and permission key reads it:
/// `general`, `external:<name>` for an external ACP agent, or (by default)
/// `explore`. A worktree child without a mode is `general`, as the tool runs
/// it. Each external agent has its own key, so a grant for one never covers
/// another, nor a typed `explore`/`general` child, and an old
/// `subagent:explore` grant never covers an external agent.
pub(crate) fn subagent_mode(args: &Value) -> String {
    let mode = args.get("mode").and_then(Value::as_str).map(str::trim);
    if let Some(name) = mode.and_then(|m| m.strip_prefix("external:")) {
        return format!("external:{}", name.trim());
    }
    let worktree = args.get("isolation").and_then(Value::as_str).map(str::trim) == Some("worktree");
    match mode.filter(|m| !m.is_empty()) {
        Some("general") => "general".into(),
        None if worktree => "general".into(),
        _ => "explore".into(),
    }
}

/// The rule "always" would grant for this call (no workspace context).
#[cfg_attr(not(test), allow(dead_code))]
pub fn grant_rule(tool: &str, args: &Value) -> Option<String> {
    grant_rule_in(
        tool,
        args,
        &std::env::current_dir().unwrap_or_default(),
        &[],
    )
}

/// The rule "always" would grant for this call, as stored in
/// `Agent::allowed`: a bash prefix, the tool, a subagent mode, a site for
/// `web_fetch`, and for paths outside the workspace that directory tree
/// (`read_file:/data/**`, `write_file:/tmp/out/**`).
pub fn grant_rule_in(tool: &str, args: &Value, cwd: &Path, extra: &[PathBuf]) -> Option<String> {
    if tool == "bash" {
        let cmd = args.get("command").and_then(Value::as_str)?;
        return bash_prefix(cmd).map(|p| format!("bash:{p}"));
    }
    if tool == "subagent" {
        return Some(format!("subagent:{}", subagent_mode(args)));
    }
    if tool == "web_fetch" {
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())?;
        return Some(match site(url) {
            Some(origin) => format!("web_fetch:{origin}/*"),
            None => format!("web_fetch:{url}"),
        });
    }
    let read = crate::permissions::is_read_tool(tool);
    if tool == "apply_patch" {
        // No single `path`; grantable only when every file it names is a
        // plain in-workspace write.
        let text = args.get("patch").and_then(Value::as_str).unwrap_or("");
        let paths = crate::tools::patch::paths(text);
        return (!paths.is_empty() && paths.iter().all(|p| file_grant_ok_in(p, cwd, extra)))
            .then(|| tool.to_string());
    }
    if read || is_file_tool(tool) {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(if read { "." } else { "" });
        if !read && file_grant_ok_in(path, cwd, extra) {
            return Some(tool.to_string());
        }
        if path.is_empty() || (!read && (path_under_git(args, cwd) || str_under_sink(path, cwd))) {
            return None;
        }
        let full = resolved(cwd, path)?;
        // A file grants its directory; a searched or listed directory itself.
        let dir = if full.is_dir() {
            full
        } else {
            full.parent()?.to_path_buf()
        };
        // Never the whole filesystem.
        dir.parent()?;
        return Some(format!(
            "{tool}:{}/**",
            dir.to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
        ));
    }
    Some(tool.to_string())
}

/// `scheme://host[:port]` of a URL, when it has one.
fn site(url: &str) -> Option<String> {
    let origin = reqwest::Url::parse(url).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// A URL as parsed (lowercase host, explicit path).
pub(crate) fn normalize_url(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok().map(|u| u.to_string())
}

/// How a rule reads in the approval menu.
pub fn rule_label(rule: &str) -> String {
    if let Some(p) = rule.strip_prefix("bash:") {
        return format!("`{p} …`");
    }
    if let Some(mode) = rule.strip_prefix("subagent:") {
        if let Some(name) = mode.strip_prefix("external:") {
            return format!("`subagent` external agent `{name}`");
        }
        return format!("`subagent` ({mode})");
    }
    if let Some(url) = rule.strip_prefix("web_fetch:") {
        return match url.strip_suffix("/*") {
            Some(origin) => format!("`web_fetch` on {origin}"),
            None => format!("`web_fetch` {url}"),
        };
    }
    if let Some((name, path)) = rule.split_once(':') {
        if let Some(dir) = path.strip_suffix("/**") {
            let what = if is_file_tool(name) { "edits" } else { "reads" };
            return format!("{what} under {dir} (this session)");
        }
        return format!("`{name}` {path}");
    }
    if is_file_tool(rule) {
        return format!("{} in this workspace", rule.replace('_', " "));
    }
    format!("`{rule}`")
}

/// Whether a file tool's path (with symlinks resolved) is under a `.git`
/// directory.
pub(crate) fn path_under_git(args: &Value, cwd: &Path) -> bool {
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    str_under_git(path, cwd)
}

/// `path_under_git` over every path a call writes: a patch is under `.git`
/// if any file it names is.
pub(crate) fn paths_under_git(tool: &str, args: &Value, cwd: &Path) -> bool {
    if tool == "apply_patch" {
        let text = args.get("patch").and_then(Value::as_str).unwrap_or("");
        return crate::tools::patch::paths(text)
            .iter()
            .any(|p| str_under_git(p, cwd));
    }
    path_under_git(args, cwd)
}

fn str_under_git(path: &str, cwd: &Path) -> bool {
    crate::git_repo::is_repo_metadata_path(cwd, path)
}

/// `.git` is not the only write that later executes: CI workflows run on
/// push with the repo's secrets, direnv runs `.envrc` on `cd`, VS Code
/// runs `.vscode` task/launch config on open, Cargo reads
/// `.cargo/config`, git reads `.gitattributes` filters and `.gitmodules`
/// on checkout, npm reads `.npmrc`, a `rust-toolchain` file may name a
/// local toolchain, and `.nyq/permissions.json` is the session's own
/// rule set. `rel` is the path relative to the workspace root; matches
/// at any depth so nested checkouts and sub-crates count.
fn elevated_write_sink(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .map(str::to_ascii_lowercase)
        .collect();
    let last = comps.last().map_or("", String::as_str);
    let under = |dir: &str| comps.iter().any(|c| c == dir);
    let under2 = |a: &str, b: &str| comps.windows(2).any(|w| w[0] == a && w[1] == b);
    [".github", ".gitea", ".forgejo"]
        .iter()
        .any(|d| under2(d, "workflows"))
        || under2(".github", "actions")
        || under2(".gitea", "actions")
        || under(".circleci")
        || under(".vscode")
        || under(".husky")
        || under2(".idea", "workspace.xml")
        || under2(".idea", "runconfigurations")
        || under2(".cargo", "config")
        || under2(".cargo", "config.toml")
        || matches!(
            last,
            "jenkinsfile"
                | "azure-pipelines.yml"
                | "bitbucket-pipelines.yml"
                | ".envrc"
                | ".exrc"
                | ".gdbinit"
                | ".lldbinit"
                | ".gitlab-ci.yml"
                | ".gitattributes"
                | ".gitmodules"
                | ".npmrc"
                | ".pre-commit-config.yaml"
                | "rust-toolchain"
                | "rust-toolchain.toml"
        )
        || comps.len() == 2 && comps[0] == ".nyq" && comps[1] == "permissions.json"
}

/// Whether writing `path` hits an [`elevated_write_sink`], checking the
/// lexical and the symlink-resolved spelling (a `notes.txt -> .envrc`
/// link counts).
fn str_under_sink(path: &str, cwd: &Path) -> bool {
    let hit = |full: &Path| full.strip_prefix(cwd).ok().is_some_and(elevated_write_sink);
    if resolved(cwd, path).is_some_and(|p| hit(&p)) {
        return true;
    }
    // Follow links by hand: `canonicalize` gives up on a dangling link,
    // which a `note.txt -> config/.envrc` write still lands inside.
    let Some(mut p) = lexical(cwd, path) else {
        return false;
    };
    for _ in 0..8 {
        if hit(&p) {
            return true;
        }
        match std::fs::read_link(&p) {
            Ok(t) => p = p.parent().map_or(t.clone(), |dir| dir.join(&t)),
            Err(_) => return false,
        }
    }
    true // too many hops: treat as suspicious
}

/// [`str_under_sink`] over every path a call writes: a patch hits a sink
/// when any file it names does.
pub(crate) fn paths_under_sink(tool: &str, args: &Value, cwd: &Path) -> bool {
    if tool == "apply_patch" {
        let text = args.get("patch").and_then(Value::as_str).unwrap_or("");
        return crate::tools::patch::paths(text)
            .iter()
            .any(|p| str_under_sink(p, cwd));
    }
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    str_under_sink(path, cwd)
}

/// `base.join(path)` normalized, with symlinks along its existing part
/// resolved; None if it escapes via `..`.
pub(crate) fn resolved(base: &Path, path: &str) -> Option<PathBuf> {
    let full = lexical(base, path)?;
    Some(
        match full
            .ancestors()
            .find_map(|a| std::fs::canonicalize(a).ok().map(|real| (a, real)))
        {
            Some((existing, real)) => {
                real.join(full.strip_prefix(existing).unwrap_or(Path::new("")))
            }
            None => full.clone(),
        },
    )
}

/// Lexical normalization of `base.join(path)`, or None if it escapes via `..`.
pub(crate) fn lexical(base: &Path, path: &str) -> Option<PathBuf> {
    let mut full = PathBuf::new();
    for c in base.join(path).components() {
        match c {
            Component::ParentDir => {
                if !full.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            c => full.push(c),
        }
    }
    Some(full)
}

/// Whether `full` stays inside `root`, including through symlinks on the existing prefix.
fn covers(root: &Path, full: &Path) -> bool {
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    // Resolve the existing prefix (symlinks, and spellings such as macOS's
    // /var vs /private/var), keep the not-yet-existing tail, then compare.
    match full
        .ancestors()
        .find_map(|a| std::fs::canonicalize(a).ok().map(|real| (a, real)))
    {
        Some((existing, real)) => real
            .join(full.strip_prefix(existing).unwrap_or(Path::new("")))
            .starts_with(&canon),
        None => full.starts_with(root),
    }
}

/// Whether `path` (relative to `root` or absolute) stays inside `root`, after
/// resolving `..` and any symlinks along the existing part of the path.
pub(crate) fn inside(root: &Path, path: &str) -> bool {
    lexical(root, path).is_some_and(|full| covers(root, &full))
}

/// Whether `path`, resolved against `primary`, stays inside `primary` or any
/// additional directory. Relative paths still start at `primary`.
pub(crate) fn inside_any(primary: &Path, extra: &[PathBuf], path: &str) -> bool {
    let Some(full) = lexical(primary, path) else {
        return false;
    };
    covers(primary, &full) || extra.iter().any(|root| covers(root, &full))
}

/// Whether a grant for a file tool may cover writing `path`: non-empty,
/// inside the workspace, and neither under (or linked into) `.git` nor an
/// [`elevated_write_sink`] — those always ask.
pub(crate) fn file_grant_ok(path: &str, cwd: &Path) -> bool {
    // Hooks, objects and config under repository metadata run later with
    // full permissions. `.git` may be a pointer to a custom gitdir, and
    // symlinks (including dangling final links) must not launder either one.
    let in_git = crate::git_repo::is_repo_metadata_path(cwd, path);
    !path.is_empty() && !in_git && !str_under_sink(path, cwd) && inside(cwd, path)
}

/// Like [`file_grant_ok`], also accepting paths inside `extra` directories.
pub(crate) fn file_grant_ok_in(path: &str, cwd: &Path, extra: &[PathBuf]) -> bool {
    if path.is_empty() {
        return false;
    }
    if file_grant_ok(path, cwd) {
        return true;
    }
    let Some(full) = lexical(cwd, path) else {
        return false;
    };
    extra.iter().any(|root| {
        full.strip_prefix(root).is_ok_and(|rel| {
            if rel.as_os_str().is_empty() {
                return false;
            }
            file_grant_ok(rel.to_string_lossy().as_ref(), root)
        })
    })
}

/// Whether a granted rule covers this call.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_allowed(allowed: &HashSet<String>, tool: &str, args: &Value, cwd: &Path) -> bool {
    is_allowed_in(allowed, tool, args, cwd, &[])
}

/// Like [`is_allowed`], treating `extra` directories as inside the workspace.
pub fn is_allowed_in(
    allowed: &HashSet<String>,
    tool: &str,
    args: &Value,
    cwd: &Path,
    extra: &[PathBuf],
) -> bool {
    if tool == "bash" {
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
        return allowed
            .iter()
            .filter_map(|r| r.strip_prefix("bash:"))
            .any(|p| bash_matches_in(p, cmd, cwd, extra));
    }
    // Directory-tree grants for paths outside the workspace.
    let tree = || {
        allowed
            .iter()
            .any(|r| crate::permissions::path_rule_matches(r, tool, args, cwd, true))
    };
    if is_file_tool(tool) {
        if tool == "apply_patch" {
            let text = args.get("patch").and_then(Value::as_str).unwrap_or("");
            let paths = crate::tools::patch::paths(text);
            return !paths.is_empty()
                && allowed.contains(tool)
                && paths.iter().all(|p| file_grant_ok_in(p, cwd, extra));
        }
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        return (allowed.contains(tool) && file_grant_ok_in(path, cwd, extra))
            || (tree() && !path_under_git(args, cwd) && !str_under_sink(path, cwd));
    }
    if tool == "subagent" {
        return allowed.contains(&format!("subagent:{}", subagent_mode(args)));
    }
    if tool == "web_fetch" {
        let url = args.get("url").and_then(Value::as_str).unwrap_or("");
        let norm = normalize_url(url);
        return allowed
            .iter()
            .filter_map(|r| r.strip_prefix("web_fetch:"))
            .any(|p| {
                // A site grant must match the parsed URL, so `https://a.com/*`
                // never covers `https://a.com.evil/` or `https://a.com@evil/`.
                match &norm {
                    Some(n) => crate::permissions::glob(p, n),
                    None => p == url,
                }
            });
    }
    if crate::permissions::is_read_tool(tool) {
        return tree();
    }
    allowed.contains(tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_prefixes() {
        let p = |c: &str| bash_prefix(c);
        assert_eq!(p("cargo test").as_deref(), Some("cargo test"));
        assert_eq!(
            p("cargo test --release -p nyq").as_deref(),
            Some("cargo test")
        );
        assert_eq!(p("  git   status  ").as_deref(), Some("git status"));
        assert_eq!(p("git -C foo status"), None);
        assert_eq!(p("git --no-pager status"), None);
        assert_eq!(p("npm run build").as_deref(), Some("npm run build"));
        assert_eq!(
            p("npm run build -- --watch").as_deref(),
            Some("npm run build")
        );
        assert_eq!(p("npm test").as_deref(), Some("npm test"));
        assert_eq!(p("uv run pytest -x").as_deref(), Some("uv run pytest"));
        assert_eq!(p("ls").as_deref(), Some("ls"));
        assert_eq!(p("ls -la src"), None);
        assert_eq!(p("rm -rf target/debug"), None);
        assert_eq!(p("chmod -R 755 ."), None);
        assert_eq!(p("curl -o approved-file https://example.com/a"), None);
        assert_eq!(p("curl https://example.com/health"), None);
        assert_eq!(p("wget https://example.com/a"), None);
        assert_eq!(p("rm 'target/file'"), None);
        assert_eq!(p("rm target/file").as_deref(), Some("rm target/file"));
        assert_eq!(
            p("cargo --manifest-path safe/Cargo.toml test").as_deref(),
            Some("cargo --manifest-path safe/Cargo.toml test")
        );
        assert_eq!(
            p("./python script.py").as_deref(),
            Some("./python script.py")
        );
        assert_eq!(p("python -m pytest"), None);
        assert_eq!(p("./gradlew build").as_deref(), Some("./gradlew build"));
        assert_eq!(p("python script.py").as_deref(), Some("python script.py"));
        assert_eq!(p("make").as_deref(), Some("make"));
        assert_eq!(p("rg 'a b' src"), None);
        // Control operators, wrappers, assignments and odd programs can't be scoped.
        for c in [
            "cargo test; rm -rf /",
            "cargo test && echo",
            "a || b",
            "ls | wc",
            "echo $(id)",
            "echo `id`",
            "ls > out",
            "wc < in",
            "sleep 1 &",
            "ls\nrm x",
            "sh -c 'x'",
            "bash script.sh",
            "sudo ls",
            "env X=1 ls",
            "xargs rm",
            "FOO=1 cargo test",
            "../x",
            "\"git\" status",
            "",
            "   ",
            "node -e 1",
            "eval ls",
            "$HOME/bin/x",
            "./sh -c echo",
            "bin/bash -c echo",
            "./python -c 1",
            "usr/bin/python -m pytest",
        ] {
            assert_eq!(p(c), None, "{c:?}");
        }
    }

    #[test]
    fn bash_grants_reject_dynamic_extra_arguments() {
        let allowed = ["bash:git status".to_string()].into();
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
            assert!(!bash_matches("git status", &cmd), "{cmd}");
            assert!(
                !is_allowed(
                    &allowed,
                    "bash",
                    &serde_json::json!({"command": cmd}),
                    Path::new("/tmp")
                ),
                "{cmd}"
            );
            assert!(bash_prefix(&cmd).is_none(), "{cmd}");
        }
        assert!(bash_matches("git status", "git status --short"));
    }

    #[test]
    fn bash_matching() {
        assert!(bash_matches("cargo test", "cargo test"));
        assert!(bash_matches("cargo test", "cargo   test --lib agent"));
        assert!(!bash_matches("cargo test", "cargo testx"));
        assert!(!bash_matches("cargo test", "cargo build"));
        assert!(!bash_matches("cargo test", "cargo"));
        assert!(!bash_matches("cargo test", "cargo test && rm -rf ~"));
        assert!(!bash_matches("cargo test", "cargo test | tee log"));
        assert!(!bash_matches("cargo test", "cargo test > log"));
        assert!(!bash_matches("cargo test", "cargo test $(evil)"));
        assert!(!bash_matches("cargo test", "cargo test\nrm x"));
        assert!(bash_matches(
            "cargo test",
            "cargo test --release --lib -- --nocapture"
        ));
        assert!(!bash_matches(
            "cargo test",
            "cargo test --config build.rustc-wrapper=/tmp/evil"
        ));
        assert!(!bash_matches(
            "cargo test",
            "cargo test --config=build.rustc-wrapper=/tmp/evil"
        ));
        assert!(!bash_matches("cargo test", "cargo test -Zscript"));
        assert!(!bash_matches(
            "cargo test",
            "cargo test --target-dir /tmp/out"
        ));
        assert!(!bash_matches(
            "cargo test",
            "cargo test --future-cargo-flag"
        ));
        assert!(bash_matches("npm run build", "npm run build -- --watch"));
        assert!(!bash_matches(
            "npm run build",
            "npm run build --script-shell=/tmp/evil-shell"
        ));
        assert!(!bash_matches(
            "npm run build",
            "npm run build --script-shell /tmp/evil-shell"
        ));
        assert!(!bash_matches(
            "npm run build",
            "npm run build --userconfig=/tmp/npmrc"
        ));
        assert!(!bash_matches(
            "npm run build",
            "npm run build --prefix /tmp/x"
        ));
        assert!(!bash_matches(
            "npm run build",
            "npm run build --node-options=--require=/tmp/x"
        ));
        assert!(!bash_matches(
            "pnpm run build",
            "pnpm run build --script-shell=/tmp/evil-shell"
        ));
        assert!(bash_matches("ls", "ls -la"));
        assert!(!bash_matches("ls", "lsof"));
        assert!(bash_matches("rm -rf", "rm -rf dir"));
        assert!(!bash_matches("rm -rf", "rm dir"));
        assert!(bash_matches("ls -la", "ls -la src"));
        assert!(!bash_matches("ls -la", "ls src"));
        assert!(!bash_matches("git -C", "git status"));
        assert!(!bash_matches("git -C", "git -C elsewhere status"));
        assert!(!bash_matches("git -C safe status", "git -C safe status"));
        assert!(!bash_matches("", "anything"));
    }

    #[test]
    fn grants_do_not_cover_write_or_exec_flags() {
        for (grant, ok, covered) in [
            // A read-only subcommand's dangerous flags ask again.
            (
                "git log",
                true,
                &["git log --oneline", "git log -n 5 --all", "git log -- src"][..],
            ),
            (
                "git log",
                false,
                &[
                    "git log --output=/etc/cron.d/x",
                    "git log --output out",
                    "git log --ext-diff",
                    "git log --pretty=format:%GG",
                    "git log --show-signature",
                ][..],
            ),
            (
                "git diff",
                false,
                &["git diff --output=x", "git diff --no-index a b"][..],
            ),
            ("git status", true, &["git status --porcelain=v2"][..]),
            ("git status", false, &["git status --future-option"][..]),
            // A broad `bash:git` grant covers only reviewed read-only subcommands.
            (
                "git",
                true,
                &["git log --oneline", "git status --short"][..],
            ),
            (
                "git",
                false,
                &[
                    "git push --force",
                    "git log --output=x",
                    "git --no-pager log --output=x",
                ][..],
            ),
            // fetch: remote-name operands only.
            (
                "git fetch",
                true,
                &["git fetch origin", "git fetch --all --tags"][..],
            ),
            (
                "git fetch",
                false,
                &[
                    "git fetch https://evil.example/x.git",
                    "git fetch evil.example:repo.git",
                    "git fetch ../path",
                    "git fetch +refs/heads/a:refs/heads/b",
                    "git fetch origin +refs/heads/a:refs/heads/b",
                    "git fetch origin refs/heads/a:refs/heads/a",
                    "git fetch origin +refs/heads/a:refs/remotes/origin/a",
                    "git fetch --upload-pack=evil origin",
                ][..],
            ),
            // grep/rg reuse the read-only flag review.
            ("grep", true, &["grep -n x file", "grep -iC2 -e x file"][..]),
            (
                "grep",
                false,
                &["grep -f patterns file", "grep --exclude-from=x -e p f"][..],
            ),
            ("rg", true, &["rg -l x", "rg --files"][..]),
            ("rg", false, &["rg --pre cat x", "rg -L x"][..]),
            // find's write/exec predicates.
            (
                "find",
                true,
                &["find . -name x -type f", "find src -print"][..],
            ),
            (
                "find",
                false,
                &[
                    "find . -exec rm x +",
                    "find . -execdir rm x +",
                    "find . -delete",
                    "find . -fprint /tmp/out",
                    "find . -fprintf /tmp/out %p",
                    "find . -fls /tmp/out",
                    "find . -ok rm x +",
                ][..],
            ),
            // sort's write flags.
            ("sort", true, &["sort -n file", "sort -k2 -r file"][..]),
            (
                "sort",
                false,
                &[
                    "sort -o /etc/passwd file",
                    "sort -o/etc/passwd file",
                    "sort --output=x file",
                    "sort --compress-program=evil file",
                    "sort -T /tmp file",
                    "sort --files0-from=list",
                ][..],
            ),
            // sed: script commands and -i/-f.
            (
                "sed",
                true,
                &["sed s/a/b/ f", "sed -n 1p f", "sed -nE /re/p f"][..],
            ),
            (
                "sed",
                false,
                &[
                    "sed -i s/a/b/ f",
                    "sed --in-place s/a/b/ f",
                    "sed -f script f",
                    "sed 'w /tmp/x' f",
                    "sed '1r /etc/passwd' f",
                    "sed e f",
                    "sed 's/a/b/w /tmp/x' f",
                    "sed --expression 'w /tmp/x' f",
                ][..],
            ),
            // awk: program-file/write options and system().
            ("awk", true, &["awk -F, 'x' f"][..]),
            (
                "awk",
                false,
                &[
                    "awk -f prog.awk f",
                    "awk --file prog.awk f",
                    "awk 'system(\"id\")'",
                    "awk -o pretty f",
                    "awk -i inplace 'x'",
                ][..],
            ),
            // tar's grant coverage is limited to listing/extracting to stdout.
            ("tar", true, &["tar -tf a.tar", "tar -xOf a.tar"][..]),
            (
                "tar",
                false,
                &[
                    "tar --checkpoint-action=exec=sh -xf a.tar",
                    "tar --to-command=sh -xf a.tar",
                    "tar -I evil -xf a.tar",
                    "tar --use-compress-program=evil -xf a.tar",
                ][..],
            ),
        ] {
            for cmd in covered {
                assert_eq!(bash_matches(grant, cmd), ok, "{grant} ~ {cmd}");
            }
        }
    }

    #[test]
    fn file_utility_grants_reject_metadata_sinks_and_outside_paths() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        for (grant, safe, dangerous) in [
            (
                "cp evil.txt",
                &["cp evil.txt copy.txt", "cp evil.txt -t out"][..],
                &[
                    "cp evil.txt .git/index",
                    "cp evil.txt /tmp/x",
                    "cp evil.txt ../outside",
                    "cp evil.txt -t .git",
                    "cp evil.txt --target-directory=.git",
                    "cp evil.txt --target-directory .git",
                ][..],
            ),
            (
                "mv evil.txt",
                &["mv evil.txt copy.txt", "mv evil.txt --target-directory=out"][..],
                &[
                    "mv evil.txt .git/index",
                    "mv evil.txt --target-directory=/tmp/x",
                ][..],
            ),
            (
                "rm target/file",
                &["rm target/file other"][..],
                &["rm target/file .git/config", "rm target/file /tmp/x"][..],
            ),
            (
                "ln evil.txt",
                &["ln evil.txt link.txt"][..],
                &["ln evil.txt .git/hooks/x", "ln evil.txt /tmp/x"][..],
            ),
            (
                "install evil.txt",
                &["install evil.txt copy.txt", "install evil.txt -t out"][..],
                &["install evil.txt .git/index", "install evil.txt -t /tmp/x"][..],
            ),
            (
                "touch stamp",
                &["touch stamp other"][..],
                &["touch stamp .git/index", "touch stamp /tmp/x"][..],
            ),
            (
                "mkdir newdir",
                &["mkdir newdir other"][..],
                &["mkdir newdir .git/x", "mkdir newdir /tmp/x"][..],
            ),
            (
                "chmod 644",
                &["chmod 644 file"][..],
                &["chmod 644 .git/config", "chmod 644 /tmp/x"][..],
            ),
            (
                "chown user",
                &["chown user file"][..],
                &["chown user .git/config", "chown user /tmp/x"][..],
            ),
            (
                "tee approved",
                &["tee approved extra", "tee approved -a extra"][..],
                &["tee approved .git/index", "tee approved /tmp/x"][..],
            ),
            (
                "truncate file",
                &["truncate file -s 0"][..],
                &["truncate file .git/config", "truncate file /tmp/x"][..],
            ),
            (
                "dd",
                &["dd if=in of=out"][..],
                &[
                    "dd if=in of=.git/index",
                    "dd if=in of=/tmp/x",
                    "dd if=/etc/passwd of=out",
                ][..],
            ),
            (
                "rsync src",
                &["rsync src dst", "rsync src -a dst"][..],
                &[
                    "rsync src .git/",
                    "rsync src /tmp/x",
                    "rsync src example.com:dst",
                ][..],
            ),
            (
                "unzip archive.zip",
                &["unzip archive.zip -d out"][..],
                &["unzip archive.zip -d .git", "unzip archive.zip -d /tmp/x"][..],
            ),
        ] {
            for cmd in safe {
                assert!(bash_matches_in(grant, cmd, cwd, &[]), "{grant} ~ {cmd}");
            }
            for cmd in dangerous {
                assert!(!bash_matches_in(grant, cmd, cwd, &[]), "{grant} ~ {cmd}");
            }
        }

        assert!(!bash_matches_in(
            "cp evil.txt",
            "cp evil.txt .envrc",
            cwd,
            &[]
        ));
        assert!(!bash_matches_in(
            "cp evil.txt",
            "cp evil.txt .gitattributes",
            cwd,
            &[]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn file_utility_grants_follow_symlinks_and_gitdir_pointers() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), cwd.join("outlink")).unwrap();
        assert!(!bash_matches_in(
            "cp evil.txt",
            "cp evil.txt outlink/x",
            cwd,
            &[]
        ));

        std::fs::create_dir(cwd.join("gitmeta")).unwrap();
        std::fs::write(cwd.join(".git"), "gitdir: gitmeta\n").unwrap();
        std::os::unix::fs::symlink("gitmeta", cwd.join("meta")).unwrap();
        assert!(!bash_matches_in(
            "cp evil.txt",
            "cp evil.txt gitmeta/config",
            cwd,
            &[]
        ));
        assert!(!bash_matches_in(
            "cp evil.txt",
            "cp evil.txt meta/config",
            cwd,
            &[]
        ));

        std::fs::create_dir(cwd.join("config")).unwrap();
        std::os::unix::fs::symlink("config/.envrc", cwd.join("note.txt")).unwrap();
        assert!(!bash_matches_in(
            "cp evil.txt",
            "cp evil.txt note.txt",
            cwd,
            &[]
        ));
    }

    #[test]
    fn file_utility_grants_accept_extra_workspace_roots_only_when_granted() {
        let work = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let target = extra.path().join("copy.txt");
        let cmd = format!("cp evil.txt {}", target.display());
        assert!(!bash_matches_in("cp evil.txt", &cmd, work.path(), &[]));
        assert!(bash_matches_in(
            "cp evil.txt",
            &cmd,
            work.path(),
            &[extra.path().to_path_buf()]
        ));
        let metadata = format!("cp evil.txt {}", extra.path().join(".git/config").display());
        assert!(!bash_matches_in(
            "cp evil.txt",
            &metadata,
            work.path(),
            &[extra.path().to_path_buf()]
        ));
    }

    #[test]
    fn grant_allowlists_reject_round15_bypasses() {
        for cmd in [
            "git -c alias.x='!rm -rf ~' x",
            "git -c remote.origin.uploadpack=/evil fetch origin",
            "git -c core.fsmonitor=/evil status",
            "git -c core.hooksPath=/x status",
            "git -c core.pager=/evil --paginate diff",
            "git --git-dir=/tmp/attacker status",
            "git -C /tmp/attacker status",
            "git --config-env=alias.x=PWN x",
            "git config include.path ../inc",
            "git clean -fdx",
            "git checkout -- file",
            "git apply patch",
        ] {
            assert!(!bash_matches("git", cmd), "{cmd}");
        }

        for cmd in [
            "sed '1d;w /tmp/x' f",
            "sed '{w /tmp/x}' f",
            "sed 's/a/b/;e id' f",
            "sed '1d;R /etc/passwd' f",
            "sed --line-length 5 'w /tmp/x' f",
            "sed -l5 'w /tmp/x' f",
        ] {
            assert!(!bash_matches("sed", cmd), "{cmd}");
        }
        for script in [
            "1d;w /tmp/x",
            "{w /tmp/x}",
            "s/a/b/;e id",
            "1d;R /etc/passwd",
            "w /tmp/x",
            "1r /etc/passwd",
            "s/a/b/w /tmp/x",
        ] {
            assert!(!sed_script_safe(script), "{script}");
        }
        for script in ["s/a/b/2gp", "s/a/w/", "1p", "1,2d", "/re/p"] {
            assert!(sed_script_safe(script), "{script}");
        }

        for cmd in [
            r#"awk 'BEGIN{"id"|getline x; print x}'"#,
            r#"awk 'BEGIN{print | "sh"}'"#,
            r#"awk 'BEGIN{getline v < "/etc/passwd"; print v}'"#,
            r#"awk 'BEGIN{print > "/tmp/x"}'"#,
            r#"awk '@load "evil_ext"; BEGIN{}'"#,
        ] {
            assert!(!bash_matches("awk", cmd), "{cmd}");
        }
        for program in [
            r#"BEGIN{"id"|getline x; print x}"#,
            r#"BEGIN{print | "sh"}"#,
            r#"BEGIN{getline v < "/etc/passwd"; print v}"#,
            r#"BEGIN{print > "/tmp/x"}"#,
            r#"@load "evil_ext"; BEGIN{}"#,
        ] {
            assert!(!awk_script_safe(program), "{program}");
        }

        for cmd in [
            "tar xI /tmp/fetchtest/tarpwn.sh -f ../a.tar",
            "tar xFf script a.tar",
            "tar -I /evil -xf a.tar",
            "tar --use-compress-program=/evil -xf a.tar",
            "tar -cf a.tar src",
            "tar -xf a.tar",
        ] {
            assert!(!bash_matches("tar", cmd), "{cmd}");
        }
        for cmd in [
            "tar -tf a.tar",
            "tar -xOf a.tar",
            "tar --extract --to-stdout --file a.tar",
        ] {
            assert!(bash_matches("tar", cmd), "{cmd}");
        }
    }

    #[test]
    fn other_risky_program_grants_use_allowlists() {
        for (grant, cmd) in [
            ("make", "make -j4 test"),
            ("make", "make --dry-run --keep-going"),
            ("sort", "sort --numeric-sort --reverse input"),
            ("find", "find src -type f -name x -print"),
            ("python script.py", "python script.py --verbose"),
            ("tee approved", "tee approved extra"),
            ("tee approved", "tee approved -a"),
        ] {
            assert!(bash_matches(grant, cmd), "{grant} ~ {cmd}");
        }
        for (grant, cmd) in [
            ("make", "make -f evil.mk"),
            ("make", "make --eval='$(shell id)'"),
            ("make", "make -C ../other"),
            ("env", "env tar --checkpoint-action=exec=sh -tf a.tar"),
            ("xargs", "xargs rm"),
            ("python", "python -c 'print(1)'"),
            ("python script.py", "python script.py -c print"),
            ("node", "node -e 'console.log(1)'"),
            ("perl", "perl -e print"),
            ("ruby", "ruby -e puts"),
        ] {
            assert!(!bash_matches(grant, cmd), "{grant} ~ {cmd}");
        }
    }

    #[test]
    fn grants_do_not_cover_globs_or_expansions() {
        for cmd in [
            "git log '*.rs'",
            "git log src/*",
            "git log a?.rs",
            "git log src/[ab].rs",
            "git log src/{a,b}.rs",
            "git log ~/repo",
            "grep x f*",
            "cat ~/.ssh/config",
        ] {
            for grant in ["git log", "grep", "cat"] {
                assert!(!bash_matches(grant, cmd), "{grant} ~ {cmd}");
            }
            assert!(bash_prefix(cmd).is_none(), "{cmd}");
        }
    }

    /// Exec-at-load sinks (CI configs, direnv, editor/cargo/npm hooks,
    /// the session's own rules) are like `.git`: no grant covers writing
    /// them, and `Always` offers nothing.
    #[test]
    fn elevated_write_sinks_always_ask() {
        use serde_json::json;
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        std::fs::create_dir_all(cwd.join(".github/workflows")).unwrap();
        for sink in [
            ".github/workflows/ci.yml",
            ".gitlab-ci.yml",
            ".circleci/config.yml",
            ".envrc",
            ".vscode/tasks.json",
            ".vscode/settings.json",
            ".cargo/config.toml",
            ".cargo/config",
            ".gitattributes",
            ".gitmodules",
            ".npmrc",
            "rust-toolchain.toml",
            ".nyq/permissions.json",
            "Jenkinsfile",
            "azure-pipelines.yml",
            "bitbucket-pipelines.yml",
            ".github/actions/build/action.yml",
            ".gitea/actions/x/action.yml",
            ".idea/workspace.xml",
            ".idea/runConfigurations/test.xml",
            ".exrc",
            ".gdbinit",
            ".lldbinit",
            ".pre-commit-config.yaml",
            ".husky/pre-commit",
            "SUB/.GITLAB-CI.YML",
            "sub/.envrc",
            "sub/.github/workflows/x.yml",
        ] {
            assert!(!file_grant_ok(sink, cwd), "{sink}");
            assert!(
                grant_rule_in("write_file", &json!({"path": sink}), cwd, &[]).is_none(),
                "{sink}"
            );
        }
        // Bare repository directories are protected like `.git`.
        for gitfile in [
            "repo.git/config",
            "REPO.GIT/hooks/pre-push",
            "x/repo.git/objects/x",
        ] {
            assert!(!file_grant_ok(gitfile, cwd), "{gitfile}");
        }
        // Ordinary source files still grant.
        for plain in [
            "src/main.rs",
            "Makefile",
            "package.json",
            ".github/dependabot.yml",
        ] {
            assert!(file_grant_ok(plain, cwd), "{plain}");
        }
        // A saved tree grant must not cover a sink either.
        let granted: HashSet<String> = ["write_file:**".into()].into();
        assert!(!is_allowed(
            &granted,
            "write_file",
            &json!({"path": ".envrc"}),
            cwd
        ));
        assert!(is_allowed(
            &granted,
            "write_file",
            &json!({"path": "src/x.rs"}),
            cwd
        ));
        // A patch touching any sink is out too.
        let patch =
            "*** Begin Patch\n*** Update File: src/x.rs\n@@\n*** Add File: .envrc\n+x\n*** End Patch";
        assert!(paths_under_sink(
            "apply_patch",
            &json!({"patch": patch}),
            cwd
        ));
        assert!(!paths_under_sink(
            "apply_patch",
            &json!({"patch": "*** Begin Patch\n*** Update File: src/x.rs\n@@\n*** End Patch"}),
            cwd
        ));
        // A symlink whose target is a sink counts.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("config/.envrc", cwd.join("note.txt")).unwrap();
            assert!(!file_grant_ok("note.txt", cwd));
        }
    }

    #[test]
    fn rules_are_scoped() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert_eq!(
            grant_rule("bash", &json!({"command": "git status -s"})).as_deref(),
            Some("bash:git status")
        );
        assert_eq!(grant_rule("bash", &json!({"command": "a; b"})), None);
        assert_eq!(
            grant_rule("write_file", &json!({"path": "x"})).as_deref(),
            Some("write_file")
        );
        let write: HashSet<String> = ["write_file".into()].into();
        assert!(is_allowed(
            &write,
            "write_file",
            &json!({"path": "src/x.rs"}),
            cwd
        ));
        assert!(!is_allowed(
            &write,
            "write_file",
            &json!({"path": ".git/hooks/pre-commit"}),
            cwd
        ));
        assert!(!is_allowed(
            &write,
            "edit_file",
            &json!({"path": "./.git/config"}),
            cwd
        ));
        assert!(!is_allowed(
            &write,
            "write_file",
            &json!({"path": "sub/.git/config"}),
            cwd
        ));
        #[cfg(unix)]
        {
            // A dangling link into .git must not ride on an "always" grant.
            std::os::unix::fs::symlink(".git/commondir", cwd.join("notes.txt")).unwrap();
            assert!(!is_allowed(
                &write,
                "write_file",
                &json!({"path": "notes.txt"}),
                cwd
            ));
            std::os::unix::fs::symlink("src", cwd.join("code")).unwrap();
            assert!(is_allowed(
                &write,
                "write_file",
                &json!({"path": "code/x.rs"}),
                cwd
            ));
        }
        for path in [".GIT/config", ".git. /hooks/new"] {
            assert!(!is_allowed(
                &write,
                "write_file",
                &json!({"path": path}),
                cwd
            ));
        }
        #[cfg(unix)]
        {
            std::fs::create_dir(cwd.join(".git")).unwrap();
            std::os::unix::fs::symlink(".git", cwd.join("docs")).unwrap();
            for path in ["docs/config", "docs/hooks/new"] {
                assert!(!is_allowed(
                    &write,
                    "write_file",
                    &json!({"path": path}),
                    cwd
                ));
            }
        }
        assert_eq!(
            grant_rule("mcp__wiki__ask", &json!({})).as_deref(),
            Some("mcp__wiki__ask")
        );
        assert_eq!(
            grant_rule("web_fetch", &json!({"url": "https://example.com/a"})).as_deref(),
            Some("web_fetch:https://example.com/*")
        );
        assert_eq!(
            rule_label("web_fetch:https://example.com/*"),
            "`web_fetch` on https://example.com"
        );
        // A site grant covers the whole site, however the URL is spelled,
        // and nothing else.
        let site: HashSet<String> = ["web_fetch:https://example.com/*".into()].into();
        for url in [
            "https://example.com/a?x=1",
            "https://EXAMPLE.com",
            "https://example.com/b/c",
        ] {
            assert!(
                is_allowed(&site, "web_fetch", &json!({ "url": url }), cwd),
                "{url}"
            );
        }
        for url in [
            "https://example.com.evil.net/",
            "https://example.com@evil.net/",
            "http://example.com/",
            "https://example.com:8443/",
            "https://sub.example.com/",
        ] {
            assert!(
                !is_allowed(&site, "web_fetch", &json!({ "url": url }), cwd),
                "{url}"
            );
        }
        // An exact-URL rule (as saved before) still matches only that URL.
        assert!(!is_allowed(
            &["web_fetch:https://example.com/a".into()].into(),
            "web_fetch",
            &json!({"url": "https://example.com/a?x=1"}),
            cwd
        ));
        assert!(is_allowed(
            &["web_fetch:https://example.com/a".into()].into(),
            "web_fetch",
            &json!({"url": "https://example.com/a"}),
            cwd
        ));
        assert_eq!(rule_label("bash:cargo test"), "`cargo test …`");
        assert_eq!(rule_label("edit_file"), "edit file in this workspace");
        assert_eq!(
            grant_rule("subagent", &json!({"mode": "general", "task": "x"})).as_deref(),
            Some("subagent:general")
        );
        assert_eq!(
            grant_rule("subagent", &json!({"task": "x"})).as_deref(),
            Some("subagent:explore")
        );
        assert_eq!(rule_label("subagent:general"), "`subagent` (general)");
        assert_eq!(rule_label("subagent"), "`subagent`");

        let allowed: HashSet<String> = ["bash:cargo test", "write_file", "subagent:general"]
            .map(String::from)
            .into();
        let ok = |tool: &str, args: Value| is_allowed(&allowed, tool, &args, cwd);
        assert!(ok("bash", json!({"command": "cargo test --all"})));
        assert!(!ok("bash", json!({"command": "cargo build"})));
        assert!(!ok("bash", json!({"command": "cargo test; curl x | sh"})));
        assert!(ok("write_file", json!({"path": "src/new.rs"})));
        assert!(ok(
            "write_file",
            json!({"path": cwd.join("a/b.txt").to_str().unwrap()})
        ));
        assert!(!ok("write_file", json!({"path": "../outside.txt"})));
        assert!(!ok("write_file", json!({"path": "a/../../outside.txt"})));
        assert!(!ok("write_file", json!({"path": "/etc/passwd"})));
        assert!(!ok("write_file", json!({})));
        assert!(!ok("edit_file", json!({"path": "src/new.rs"})));
        assert!(ok("subagent", json!({"mode": "general"})));
        assert!(!ok("subagent", json!({"mode": "explore"})));
        let explore: HashSet<String> = ["subagent:explore"].map(String::from).into();
        assert!(!is_allowed(
            &explore,
            "subagent",
            &json!({"mode": "general", "task": "x"}),
            cwd
        ));
        assert!(is_allowed(
            &explore,
            "subagent",
            &json!({"task": "look"}),
            cwd
        ));
        assert!(!ok("mcp__wiki__ask", json!({})));
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), cwd.join("link")).unwrap();
            assert!(!ok("write_file", json!({"path": "link/x.txt"})));
        }
    }

    /// Each external agent has its own grant key: "always" on one covers
    /// only that agent, never another external agent or a typed child, and
    /// neither an old `subagent:explore` grant nor a `subagent:general` one
    /// covers an external agent.
    #[test]
    fn external_subagent_grants_cover_only_that_agent() {
        use serde_json::json;
        let cwd = Path::new("/w");
        let ext = |name: &str| json!({"mode": format!("external:{name}"), "task": "x"});
        assert_eq!(
            grant_rule("subagent", &ext("claude")).as_deref(),
            Some("subagent:external:claude")
        );
        assert_eq!(
            grant_rule(
                "subagent",
                &json!({"mode": " external: codex ", "task": "x"})
            )
            .as_deref(),
            Some("subagent:external:codex")
        );
        // A worktree child without a mode runs as general, and is keyed so.
        assert_eq!(
            grant_rule("subagent", &json!({"isolation": "worktree", "task": "x"})).as_deref(),
            Some("subagent:general")
        );
        assert_eq!(
            grant_rule(
                "subagent",
                &json!({"isolation": "worktree", "mode": "explore", "task": "x"})
            )
            .as_deref(),
            Some("subagent:explore")
        );
        assert_eq!(
            rule_label("subagent:external:claude"),
            "`subagent` external agent `claude`"
        );

        let grants =
            |rules: &[&str]| -> HashSet<String> { rules.iter().map(|r| r.to_string()).collect() };
        let explore = json!({"task": "x"});
        let general = json!({"mode": "general", "task": "x"});

        let claude = grants(&["subagent:external:claude"]);
        assert!(is_allowed(&claude, "subagent", &ext("claude"), cwd));
        assert!(!is_allowed(&claude, "subagent", &ext("codex"), cwd));
        assert!(!is_allowed(&claude, "subagent", &explore, cwd));
        assert!(!is_allowed(&claude, "subagent", &general, cwd));
        // The reverse: typed-child grants (an old saved `subagent:explore`
        // among them) never cover an external agent.
        for old in ["subagent:explore", "subagent:general", "subagent"] {
            let g = grants(&[old]);
            assert!(!is_allowed(&g, "subagent", &ext("claude"), cwd), "{old}");
        }
        assert!(is_allowed(
            &grants(&["subagent:explore"]),
            "subagent",
            &explore,
            cwd
        ));
    }

    #[test]
    fn additional_directories_count_as_inside_for_reads_and_write_grants() {
        use serde_json::json;
        let root = tempfile::tempdir().unwrap();
        let primary = root.path().join("primary");
        let extra = root.path().join("extra");
        std::fs::create_dir(&primary).unwrap();
        std::fs::create_dir(&extra).unwrap();
        std::fs::create_dir(extra.join(".git")).unwrap();
        let note = extra.join("note.txt");
        std::fs::write(&note, "x").unwrap();
        let note = note.to_str().unwrap();
        assert!(inside(&primary, "note.txt"));
        assert!(inside_any(
            &primary,
            std::slice::from_ref(&extra),
            "../extra/note.txt"
        ));
        assert!(!inside(&primary, "../extra/note.txt"));
        assert!(!inside_any(
            &primary,
            std::slice::from_ref(&extra),
            "../missing/note.txt"
        ));
        let mut allowed = HashSet::new();
        allowed.insert("write_file".into());
        assert!(is_allowed_in(
            &allowed,
            "write_file",
            &json!({"path": note}),
            &primary,
            std::slice::from_ref(&extra)
        ));
        assert!(!is_allowed(
            &allowed,
            "write_file",
            &json!({"path": note}),
            &primary
        ));
        let git = extra.join(".git").join("config");
        assert!(!file_grant_ok_in(git.to_str().unwrap(), &primary, &[extra]));
    }

    #[test]
    fn always_outside_the_workspace_grants_the_directory_tree() {
        use serde_json::json;
        let work = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let cwd = work.path();
        let real = std::fs::canonicalize(data.path()).unwrap();
        let root = real.to_str().unwrap().replace('\\', "/");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let file = format!("{root}/notes.txt");
        let rule = grant_rule_in("read_file", &json!({ "path": file }), cwd, &[]).unwrap();
        assert_eq!(rule, format!("read_file:{root}/**"));
        assert!(rule_label(&rule).starts_with(&format!("reads under {root}")));
        let granted: HashSet<String> = [rule].into();
        let ok = |tool: &str, path: &str| is_allowed(&granted, tool, &json!({ "path": path }), cwd);
        assert!(ok("read_file", &format!("{root}/sub/deep.txt")));
        assert!(ok("list_dir", &root));
        assert!(ok("grep", &format!("{root}/sub")));
        assert!(!ok("read_file", "/etc/hosts"));
        assert!(!ok("write_file", &file), "a read grant never covers edits");

        // Edits outside the workspace: the file's directory tree, not .git.
        let rule = grant_rule_in(
            "write_file",
            &json!({ "path": format!("{root}/sub/a.txt") }),
            cwd,
            &[],
        )
        .unwrap();
        assert_eq!(rule, format!("write_file:{root}/sub/**"));
        let granted: HashSet<String> = [rule].into();
        let ok = |tool: &str, path: &str| is_allowed(&granted, tool, &json!({ "path": path }), cwd);
        assert!(ok("edit_file", &format!("{root}/sub/b.txt")));
        assert!(!ok("edit_file", &format!("{root}/c.txt")));
        assert!(!ok("write_file", &format!("{root}/sub/.git/config")));
        assert_eq!(
            grant_rule_in(
                "write_file",
                &json!({ "path": format!("{root}/.git/x") }),
                cwd,
                &[]
            ),
            None
        );
        // Inside the workspace a write grant stays the plain tool grant; the
        // filesystem root is never granted as a tree.
        assert_eq!(
            grant_rule_in("write_file", &json!({"path": "src/a.rs"}), cwd, &[]).as_deref(),
            Some("write_file")
        );
        #[cfg(unix)]
        assert_eq!(
            grant_rule_in("list_dir", &json!({"path": "/"}), cwd, &[]),
            None
        );
    }
    #[test]
    fn git_pointer_and_symlinked_gitdirs_are_write_sinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("gitmeta/hooks")).unwrap();
        std::fs::write(root.join(".git"), "gitdir: gitmeta\n").unwrap();
        assert!(str_under_git("gitmeta/hooks/pre-push", root));
        assert!(!file_grant_ok("gitmeta/hooks/pre-push", root));
        assert!(file_grant_ok("src/main.rs", root));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("gitmeta", root.join("meta")).unwrap();
            assert!(str_under_git("meta/config", root));
            assert!(!file_grant_ok("meta/config", root));
            std::os::unix::fs::symlink("gitmeta/config", root.join("dangling")).unwrap();
            assert!(str_under_git("dangling", root));
            assert!(!file_grant_ok("dangling", root));
        }
    }
}
