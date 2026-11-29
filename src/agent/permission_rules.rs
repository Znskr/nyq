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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Read,
    Mutating,
    Other,
    Unknown,
}

/// Verbs that change local, remote, or deployment state. The list is
/// deliberately conservative: one of these words anywhere after a read-action
/// grant makes the command ask again.
const MUTATING_VERBS: &[&str] = &[
    "add",
    "apply",
    "approve",
    "clean",
    "close",
    "comment",
    "commit",
    "cp",
    "create",
    "delete",
    "deploy",
    "destroy",
    "edit",
    "fix",
    "import",
    "install",
    "kill",
    "login",
    "logout",
    "merge",
    "mv",
    "patch",
    "post",
    "prune",
    "publish",
    "push",
    "put",
    "release",
    "remove",
    "rename",
    "restart",
    "review",
    "rm",
    "send",
    "set",
    "start",
    "stop",
    "sync",
    "tag",
    "uninstall",
    "update",
    "upload",
    "write",
];
/// Read/action words used to recognize where a multi-word CLI command path
/// ends (`gcloud compute instances list`, `aws ec2 describe-instances`).
const READ_VERBS: &[&str] = &[
    "can-i", "cat", "check", "describe", "diff", "find", "get", "help", "inspect", "list", "log",
    "logs", "ls", "query", "read", "search", "show", "status", "verify", "version", "view",
    "whoami",
];
/// Verbs that are actions but neither plainly read-only nor one of the
/// mutating verbs above (`terraform plan`, `gh api`, `cargo test`).
const OTHER_ACTION_VERBS: &[&str] = &[
    "api", "audit", "bench", "build", "fmt", "plan", "test", "validate",
];

fn verb_listed(word: &str, verbs: &[&str]) -> bool {
    verbs.iter().any(|verb| {
        word == *verb
            || (word.len() > verb.len()
                && word.starts_with(verb)
                && word.as_bytes().get(verb.len()) == Some(&b'-'))
    })
}

fn action_kind(word: &str) -> ActionKind {
    let lower = word.to_ascii_lowercase();
    if verb_listed(&lower, MUTATING_VERBS) {
        ActionKind::Mutating
    } else if verb_listed(&lower, READ_VERBS) {
        ActionKind::Read
    } else if verb_listed(&lower, OTHER_ACTION_VERBS) {
        ActionKind::Other
    } else {
        ActionKind::Unknown
    }
}

/// How many leading positional words form the command/action path. A first
/// action verb ends it immediately (`kubectl get`); otherwise keep words until
/// an action (`gh pr list`, `gcloud compute instances list`). When no action
/// can be recognized, the whole positional shape stays
/// in the grant, making it narrower rather than broader than what was approved.
fn action_path_len(positionals: &[&str]) -> usize {
    let Some(first) = positionals.first() else {
        return 0;
    };
    if action_kind(first) != ActionKind::Unknown {
        return 1;
    }
    for (i, word) in positionals.iter().enumerate().skip(1) {
        if action_kind(word) != ActionKind::Unknown {
            return i + 1;
        }
    }
    positionals.len()
}

fn first_action_kind(want: &[&str]) -> ActionKind {
    want.iter()
        .skip(1)
        .filter(|w| !is_flag(w))
        .map(|w| action_kind(w))
        .find(|kind| *kind != ActionKind::Unknown)
        .unwrap_or(ActionKind::Unknown)
}

/// Programs with a hand-written trailing-flags model in [`tail_flags_ok_in`].
fn modelled_tail_program(base: &str) -> bool {
    matches!(
        base,
        "git"
            | "cargo"
            | "grep"
            | "rg"
            | "find"
            | "sort"
            | "sed"
            | "awk"
            | "gawk"
            | "mawk"
            | "tar"
            | "make"
            | "dd"
            | "rsync"
            | "cpio"
            | "7z"
            | "7za"
            | "7zr"
            | "patch"
            | "ed"
            | "ex"
            | "env"
            | "xargs"
    ) || RUNNERS.contains(&base)
        || INTERPRETERS.contains(&base)
        || crate::fileutil::file_command_spec(base).is_some()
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

/// Whether an unzip argv contains one of the modes that never writes archive
/// members to the filesystem. This deliberately looks at spellings rather than
/// paths; it is used only to avoid offering a durable grant for extraction.
fn unzip_nonextracting_mode(words: &[&str]) -> bool {
    words.iter().skip(1).any(|w| {
        w.starts_with('-')
            && !w.starts_with("--")
            && w.as_bytes()[1..]
                .iter()
                .any(|b| matches!(b, b'l' | b't' | b'p' | b'v' | b'Z'))
    })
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
    if base == "unzip" && !unzip_nonextracting_mode(&words) {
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
    let mut positionals = Vec::new();
    let mut j = i;
    while let Some(word) = words.get(j) {
        if is_flag(word) {
            break;
        }
        if !plain_word(word) {
            // A quoted, escaped, or otherwise unparsed operand must not fall
            // back to a shorter grant (`rm 'file'` is not `rm`).
            return None;
        }
        positionals.push(*word);
        j += 1;
    }
    let action_len = action_path_len(&positionals);
    prefix.extend(positionals.iter().take(action_len));
    // Unmodelled CLIs have no safe flag algebra: a durable grant is offered
    // only when the approved invocation itself carries no trailing flags.
    // Otherwise the grant would purport to cover the action while refusing
    // the very shape the user approved.
    if !modelled_tail_program(base) && words[j..].iter().any(|w| is_flag(w)) {
        return None;
    }
    Some(prefix.join(" "))
}



/// The exact argv of a simple shell command as a durable boundary grant.
/// The `=v2:` marker means exact element-wise argv equality after static
/// shell lexing, encoded as a JSON list so whitespace and empty arguments
/// round-trip losslessly; control operators, expansions and other dynamic
/// words have no exact rule.
fn bash_static_argv(cmd: &str) -> Option<Vec<String>> {
    let tokens = crate::command_effect::lex(cmd)?;
    let words: Option<Vec<String>> = tokens
        .into_iter()
        .map(|token| match token {
            crate::command_effect::Token::Word(w) if !w.dynamic => Some(w.text),
            _ => None,
        })
        .collect();
    let words = words?;
    (!words.is_empty()).then_some(words)
}

fn executable_candidate(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        crate::winpath::canonicalize(path).ok()
    } else {
        None
    }
}

fn resolve_program_in(program: &str, cwd: &Path, path_entries: &[PathBuf]) -> Option<PathBuf> {
    if program.is_empty() || program.contains('\0') {
        return None;
    }
    let raw = Path::new(program);
    if raw.components().count() > 1 || program.contains('/') || program.contains('\\') {
        let path = if raw.is_absolute() { raw.to_path_buf() } else { cwd.join(raw) };
        return executable_candidate(&path);
    }
    #[allow(unused_mut)]
    let mut names = vec![program.to_string()];
    #[cfg(windows)]
    if !program.to_ascii_lowercase().ends_with(".exe") {
        names.push(format!("{program}.exe"));
        names.push(format!("{program}.bat"));
        names.push(format!("{program}.cmd"));
    }
    for dir in path_entries {
        for name in &names {
            if let Some(found) = executable_candidate(&dir.join(name)) {
                return Some(found);
            }
        }
    }
    None
}


fn device_inode(meta: &std::fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return Some(format!("{}:{}", meta.dev(), meta.ino()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return Some(format!(
            "{}:{}",
            meta.volume_serial_number()?,
            meta.file_index()?
        ));
    }
    #[allow(unreachable_code)]
    None
}


/// Stable object identity for an exact grant. File identity, size and hash
/// come from one open descriptor (through `fstat`/the same read stream on
/// Unix-like platforms), so they describe one object rather than a sequence of
/// pathname re-stats. Directory identity uses metadata because directories are
/// pinned as containers, not hashed byte streams.
fn object_identity(path: &Path, file_content: bool) -> Option<String> {
    use sha2::{Digest, Sha256};
    const MAX_EXECUTABLE_HASH_BYTES: u64 = 256 * 1024 * 1024;
    if file_content {
        let mut file = std::fs::File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if meta.len() > MAX_EXECUTABLE_HASH_BYTES {
            return None;
        }
        let object = device_inode(&meta)?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher).ok()?;
        let hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        return Some(format!("{object}:{}:{}", meta.len(), hash));
    }
    let meta = std::fs::metadata(path).ok()?;
    device_inode(&meta)
}

fn resolve_program(program: &str, cwd: &Path) -> Option<PathBuf> {
    let path_entries: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    resolve_program_in(program, cwd, &path_entries)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LauncherChain {
    shim: PathBuf,
    shim_object: String,
    interpreter: Option<PathBuf>,
    interpreter_object: Option<String>,
    target: Option<PathBuf>,
    target_object: Option<String>,
}

fn canonical_executable(path: &Path) -> Option<PathBuf> {
    crate::winpath::canonicalize(path).ok().filter(|p| p.is_file())
}

fn script_interpreter(script: &Path, cwd: &Path) -> Option<Option<PathBuf>> {
    use std::io::Read;
    let mut file = std::fs::File::open(script).ok()?;
    let mut bytes = Vec::new();
    file.by_ref().take(512).read_to_end(&mut bytes).ok()?;
    if !bytes.starts_with(b"#!") {
        return Some(None);
    }
    let end = bytes.iter().position(|b| *b == b'\n').unwrap_or(bytes.len());
    let line = std::str::from_utf8(&bytes[2..end]).ok()?.trim();
    let mut parts = line.split_whitespace();
    let interp = parts.next()?;
    let resolve = |name: &str| {
        let path = Path::new(name);
        if path.is_absolute() {
            canonical_executable(path)
        } else {
            resolve_program(name, cwd).and_then(|p| canonical_executable(&p))
        }
    };
    let interpreter = if program_base(interp) == "env" {
        resolve(parts.next()?)
    } else {
        resolve(interp)
    }?;
    Some(Some(interpreter))
}

fn tool_which(tool: &str, manager: &str, cwd: &Path) -> Option<PathBuf> {
    resolve_program(manager, cwd)?;
    let out = std::process::Command::new(manager)
        .arg("which")
        .arg(tool)
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    canonical_executable(Path::new(text.lines().next()?.trim()))
}

fn looks_like_rustup_proxy(program: &Path, cwd: &Path) -> bool {
    program
        .parent()
        .is_some_and(|p| p.ends_with(".cargo/bin"))
        && resolve_program("rustup", cwd).is_some()
}

fn resolve_launcher(program: &Path, tool: &str, cwd: &Path) -> Option<LauncherChain> {
    let shim = canonical_executable(program)?;
    let shim_object = object_identity(&shim, true)?;
    let mut chain = LauncherChain {
        shim: shim.clone(),
        shim_object,
        interpreter: None,
        interpreter_object: None,
        target: None,
        target_object: None,
    };
    match script_interpreter(&shim, cwd)? {
        Some(interpreter) => {
            chain.interpreter_object = object_identity(&interpreter, true);
            chain.interpreter = chain.interpreter_object.as_ref().map(|_| interpreter);
        }
        None => {
            // Resolve the common binary-proxy version managers. nvm/fnm often
            // resolve directly to a versioned binary; that canonical binary is
            // already the final object. rustup/pyenv/mise/asdf are asked for
            // their own resolution whenever the shim shape or manager is present.
            let managers: &[&str] = if looks_like_rustup_proxy(&shim, cwd) {
                &["rustup"]
            } else if shim.components().any(|c| c.as_os_str() == "shims") {
                &["pyenv", "mise", "asdf"]
            } else {
                &[]
            };
            for manager in managers {
                if let Some(target) = tool_which(tool, manager, cwd) {
                    if target != shim {
                        chain.target_object = object_identity(&target, true);
                        chain.target = chain.target_object.as_ref().map(|_| target);
                    }
                    break;
                }
            }
        }
    }
    Some(chain)
}

fn hash_labelled_bytes(h: &mut sha2::Sha256, label: &str, bytes: &[u8]) {
    use sha2::Digest;
    h.update((label.len() as u64).to_be_bytes());
    h.update(label.as_bytes());
    h.update((bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}

fn hash_config_file(h: &mut sha2::Sha256, label: &str, path: &Path) -> Option<()> {
    use sha2::Digest;
    let label = format!("file:{label}:{}", path.display());
    match std::fs::read(path) {
        Ok(bytes) => hash_labelled_bytes(h, &label, &bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            h.update((label.len() as u64).to_be_bytes());
            h.update(label.as_bytes());
            h.update([0]);
        }
        Err(_) => return None,
    }
    Some(())
}

fn hash_env_value(
    h: &mut sha2::Sha256,
    name: &str,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) {
    use sha2::Digest;
    let label = format!("env:{name}");
    h.update((label.len() as u64).to_be_bytes());
    h.update(label.as_bytes());
    match getenv(name) {
        Some(value) => hash_labelled_bytes(h, "present", value.as_encoded_bytes()),
        None => h.update([0]),
    }
}

fn non_empty_env(
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    names: &[&str],
) -> Option<PathBuf> {
    names
        .iter()
        .find_map(|name| getenv(name))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Fingerprint the launcher-configuration closure visible to exact bash
/// grants: workspace files at the cwd and every ancestor, relevant user/global
/// tool configuration, and the environment variables that select those files.
/// Missingness is part of the hash. This deliberately over-approximates a few
/// tool-specific lookup chains; an occasional unnecessary reprompt is safe,
/// while a missed executable-altering config input is not.
fn workspace_config_fingerprint_with(
    cwd: &Path,
    home: Option<&Path>,
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    const TREE_INPUTS: &[&str] = &[
        ".cargo/config", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml",
        ".npmrc", "package.json", "pyproject.toml", "pytest.ini", "conftest.py",
        ".yarnrc.yml", ".yarnrc", ".pnpmfile.cjs", "bunfig.toml",
        ".tool-versions", ".nvmrc", ".node-version", ".python-version", "mise.toml", ".mise.toml",
    ];
    let mut h = Sha256::new();
    for dir in cwd.ancestors() {
        for rel in TREE_INPUTS {
            hash_config_file(&mut h, "workspace-tree", &dir.join(rel))?;
        }
    }

    // Cargo merges configuration up the workspace tree (covered above) and
    // then reads `$CARGO_HOME/config*`; CARGO_HOME itself also changes the
    // rustup/cargo installation closure.
    hash_env_value(&mut h, "CARGO_HOME", getenv);
    // Executable-selecting launcher environment is part of the durable grant.
    // CARGO_* is a family rather than a fixed list (target runners/linkers and
    // build overrides are per-target), so hash that family in sorted order.
    let mut cargo_env: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
        .filter_map(|(name, value)| name.into_string().ok().map(|n| (n, value)))
        .filter(|(name, _)| name.starts_with("CARGO_"))
        .collect();
    cargo_env.sort();
    for (name, value) in cargo_env {
        hash_labelled_bytes(&mut h, &format!("env-pattern:{name}"), value.as_encoded_bytes());
    }
    for name in [
        "RUSTUP_TOOLCHAIN", "RUSTFLAGS", "NODE_OPTIONS", "PYTHONPATH",
        "CARGO_BUILD_RUSTC", "CARGO_ENCODED_RUSTFLAGS",
    ] {
        hash_env_value(&mut h, name, getenv);
    }
    let cargo_home = non_empty_env(getenv, &["CARGO_HOME"])
        .or_else(|| home.map(|home| home.join(".cargo")));
    if let Some(cargo_home) = cargo_home {
        hash_config_file(&mut h, "cargo-home", &cargo_home.join("config"))?;
        hash_config_file(&mut h, "cargo-home", &cargo_home.join("config.toml"))?;
    } else {
        hash_labelled_bytes(&mut h, "cargo-home-missing", &[]);
    }

    // rustup proxies read their settings outside the workspace. Include the
    // selecting environment variable and the settings file in the default or
    // selected root.
    hash_env_value(&mut h, "RUSTUP_HOME", getenv);
    let rustup_home = non_empty_env(getenv, &["RUSTUP_HOME"])
        .or_else(|| home.map(|home| home.join(".rustup")));
    if let Some(root) = rustup_home {
        hash_config_file(&mut h, "rustup", &root.join("settings.toml"))?;
    }

    // npm reads the nearest project `.npmrc` (covered through ancestors), a
    // userconfig and one globalconfig. Honor the environment overrides and
    // otherwise fingerprint the standard global locations as a conservative
    // union because deriving npm's installation prefix would require running
    // the very launcher being pinned.
    for name in [
        "NPM_CONFIG_USERCONFIG", "npm_config_userconfig",
        "NPM_CONFIG_GLOBALCONFIG", "npm_config_globalconfig",
        "NPM_CONFIG_PREFIX", "npm_config_prefix",
    ] {
        hash_env_value(&mut h, name, getenv);
    }
    let userconfig = non_empty_env(getenv, &["NPM_CONFIG_USERCONFIG", "npm_config_userconfig"])
        .or_else(|| home.map(|home| home.join(".npmrc")));
    if let Some(path) = userconfig {
        hash_config_file(&mut h, "npm-user", &path)?;
    } else {
        hash_labelled_bytes(&mut h, "npm-user-missing", &[]);
    }
    let globalconfig = non_empty_env(getenv, &["NPM_CONFIG_GLOBALCONFIG", "npm_config_globalconfig"]);
    let prefix = non_empty_env(getenv, &["NPM_CONFIG_PREFIX", "npm_config_prefix"]);
    if let Some(path) = globalconfig {
        hash_config_file(&mut h, "npm-global", &path)?;
    } else if let Some(prefix) = prefix {
        hash_config_file(&mut h, "npm-global", &prefix.join("etc/npmrc"))?;
    } else {
        for path in [
            Path::new("/etc/npmrc"),
            Path::new("/usr/etc/npmrc"),
            Path::new("/usr/local/etc/npmrc"),
            Path::new("/opt/homebrew/etc/npmrc"),
        ] {
            hash_config_file(&mut h, "npm-global", path)?;
        }
    }

    // Common user-level version-manager state. Ancestor `.nvmrc`,
    // `.tool-versions` and `.python-version` files are already covered above;
    // these are fallback/global inputs used when the workspace chain ends
    // before the user's home or outside it.
    if let Some(home) = home {
        for rel in [
            ".tool-versions",
            ".python-version",
            ".pyenv/version",
            ".config/mise/config.toml",
        ] {
            hash_config_file(&mut h, "version-manager-user", &home.join(rel))?;
        }
    } else {
        hash_labelled_bytes(&mut h, "version-manager-home-missing", &[]);
    }

    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn workspace_config_fingerprint(cwd: &Path) -> Option<String> {
    workspace_config_fingerprint_with(cwd, dirs::home_dir().as_deref(), &|name| {
        std::env::var_os(name)
    })
}

/// The exact argv of a simple shell command as a durable boundary grant,
/// including the final launcher chain and workspace configuration inputs that
/// can change what the launcher executes.
pub fn bash_exact_rule_in(cmd: &str, cwd: &Path) -> Option<String> {
    bash_exact_rule_for_shell(cmd, cwd, crate::sandbox::shell_is_cmd_fallback())
}

pub(crate) fn bash_exact_rule_for_shell(cmd: &str, cwd: &Path, cmd_fallback: bool) -> Option<String> {
    if cmd_fallback {
        return None;
    }
    let words = bash_static_argv(cmd)?;
    let program = resolve_program(&words[0], cwd)?;
    let chain = resolve_launcher(&program, &words[0], cwd)?;
    let workspace_object = object_identity(cwd, false)?;
    let config = workspace_config_fingerprint(cwd)?;
    let value = serde_json::json!({
        "argv": words,
        "program": chain.shim.to_string_lossy(),
        "programObject": chain.shim_object,
        "interpreter": chain.interpreter.as_ref().map(|p| p.to_string_lossy()),
        "interpreterObject": chain.interpreter_object,
        "target": chain.target.as_ref().map(|p| p.to_string_lossy()),
        "targetObject": chain.target_object,
        "config": config,
        "workspace": crate::grants::workspace_key(cwd),
        "workspaceObject": workspace_object,
    });
    serde_json::to_string(&value)
        .ok()
        .map(|body| format!("bash:=v4:{body}"))
}

#[derive(Clone, Debug)]
struct ExactBinding {
    argv: Vec<String>,
    program: String,
    program_object: String,
    interpreter: Option<String>,
    interpreter_object: Option<String>,
    target: Option<String>,
    target_object: Option<String>,
    config: String,
    workspace: String,
    workspace_object: String,
}

fn opt_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn bash_exact_binding_full(rule: &str) -> Option<ExactBinding> {
    let exact = rule.strip_prefix("bash:=v4:")?;
    let value: Value = serde_json::from_str(exact).ok()?;
    let argv: Option<Vec<String>> = value.get("argv")?.as_array()?.iter()
        .map(|v| v.as_str().map(str::to_string)).collect();
    Some(ExactBinding {
        argv: argv?,
        program: value.get("program")?.as_str()?.to_string(),
        program_object: value.get("programObject")?.as_str()?.to_string(),
        interpreter: opt_string(&value, "interpreter"),
        interpreter_object: opt_string(&value, "interpreterObject"),
        target: opt_string(&value, "target"),
        target_object: opt_string(&value, "targetObject"),
        config: value.get("config")?.as_str()?.to_string(),
        workspace: value.get("workspace")?.as_str()?.to_string(),
        workspace_object: value.get("workspaceObject")?.as_str()?.to_string(),
    })
}

pub fn bash_exact_binding(rule: &str) -> Option<(Vec<String>, String, String)> {
    let full = bash_exact_binding_full(rule)?;
    Some((full.argv, full.program, full.workspace))
}

/// The exact argv words a `bash:=…` rule names, for display/migration.
pub fn bash_exact_words(rule: &str) -> Option<Vec<String>> {
    if let Some((argv, _, _)) = bash_exact_binding(rule) {
        return Some(argv);
    }
    let exact = rule.strip_prefix("bash:=v2:")?;
    let Value::Array(items) = serde_json::from_str::<Value>(exact).ok()? else {
        return None;
    };
    let words: Option<Vec<String>> = items
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect();
    let words = words?;
    (!words.is_empty()).then_some(words)
}

#[allow(dead_code)]
pub fn bash_exact_matches(rule: &str, cmd: &str) -> bool {
    let Ok(cwd) = std::env::current_dir() else { return false };
    bash_exact_matches_in(rule, cmd, &cwd)
}

fn exact_binding_matches(bound: &ExactBinding, words: &[String], cwd: &Path) -> bool {
    if bound.workspace != crate::grants::workspace_key(cwd)
        || object_identity(cwd, false).as_deref() != Some(bound.workspace_object.as_str())
        || workspace_config_fingerprint(cwd).as_deref() != Some(bound.config.as_str())
        || words != bound.argv
    {
        return false;
    }
    let Some(program) = resolve_program(&words[0], cwd) else { return false };
    let Some(chain) = resolve_launcher(&program, &words[0], cwd) else { return false };
    chain.shim.to_string_lossy() == bound.program
        && chain.shim_object == bound.program_object
        && chain.interpreter.as_ref().map(|p| p.to_string_lossy().into_owned()) == bound.interpreter
        && chain.interpreter_object == bound.interpreter_object
        && chain.target.as_ref().map(|p| p.to_string_lossy().into_owned()) == bound.target
        && chain.target_object == bound.target_object
}

pub fn bash_exact_matches_in(rule: &str, cmd: &str, cwd: &Path) -> bool {
    bash_exact_matches_for_shell(rule, cmd, cwd, crate::sandbox::shell_is_cmd_fallback())
}

pub(crate) fn bash_exact_matches_for_shell(rule: &str, cmd: &str, cwd: &Path, cmd_fallback: bool) -> bool {
    if cmd_fallback {
        return false;
    }
    let Some(bound) = bash_exact_binding_full(rule) else { return false };
    let Some(words) = bash_static_argv(cmd) else { return false };
    exact_binding_matches(&bound, &words, cwd)
}

/// Direct execution plan for an exact grant. `fd_slots` identifies the argv
/// positions naming executable objects so Linux can execute those objects
/// through inherited `/proc/self/fd` descriptors instead of re-opening paths.
#[derive(Clone, Debug)]
pub struct BashExactExec {
    pub argv: Vec<String>,
    pub fd_slots: Vec<(usize, PathBuf, String)>,
}

/// Rebuild the direct execution argv for an exact grant. Script launchers run
/// their pinned interpreter with the pinned script; version-manager shims run
/// their resolved final target; ordinary executables run the pinned canonical
/// executable. No shell PATH resolution is involved.
pub fn bash_exact_exec_argv_in(rule: &str, cmd: &str, cwd: &Path) -> Option<BashExactExec> {
    let bound = bash_exact_binding_full(rule)?;
    let words = bash_static_argv(cmd)?;
    if !exact_binding_matches(&bound, &words, cwd) {
        return None;
    }
    if let Some(target) = bound.target {
        let mut argv = vec![target.clone()];
        argv.extend(words.iter().skip(1).cloned());
        return Some(BashExactExec { argv, fd_slots: vec![(0, PathBuf::from(target), bound.target_object.clone().unwrap_or_default())] });
    }
    if let Some(interpreter) = bound.interpreter {
        let mut argv = vec![interpreter.clone(), bound.program.clone()];
        argv.extend(words.iter().skip(1).cloned());
        return Some(BashExactExec {
            argv,
            fd_slots: vec![
                (0, PathBuf::from(interpreter), bound.interpreter_object.clone().unwrap_or_default()),
                (1, PathBuf::from(bound.program.clone()), bound.program_object.clone()),
            ],
        });
    }
    let mut argv = vec![bound.program.clone()];
    argv.extend(words.iter().skip(1).cloned());
    Some(BashExactExec { argv, fd_slots: vec![(0, PathBuf::from(bound.program.clone()), bound.program_object.clone())] })
}

/// Find a usable exact execution argv among durable/session allow rules.
pub fn bash_exact_exec_for_rules<'a>(
    rules: impl IntoIterator<Item = &'a String>,
    cmd: &str,
    cwd: &Path,
) -> Option<BashExactExec> {
    rules.into_iter().find_map(|rule| bash_exact_exec_argv_in(rule, cmd, cwd))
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

fn copy_like_recursive(base: &str, parsed: &crate::fileutil::ParsedFileCommand<'_>) -> bool {
    match base {
        "cp" => {
            parsed.has_bool_long("archive")
                || parsed.has_bool_long("recursive")
                || parsed.has_bool_short(b'a')
                || parsed.has_bool_short(b'r')
                || parsed.has_bool_short(b'R')
        }
        // `-R` is `--relative` rather than recursion for rsync, but both make
        // the destination member set differ from basename(source); durable
        // grants fail closed for either shape.
        "rsync" => {
            parsed.has_bool_long("archive")
                || parsed.has_bool_long("recursive")
                || parsed.has_bool_long("relative")
                || parsed.has_bool_short(b'a')
                || parsed.has_bool_short(b'r')
                || parsed.has_bool_short(b'R')
        }
        _ => false,
    }
}

fn copy_shape_unmodelled(base: &str, parsed: &crate::fileutil::ParsedFileCommand<'_>) -> bool {
    match base {
        // `--parents` writes DEST/path/of/source rather than DEST/basename.
        "cp" => parsed.has_bool_long("parents"),
        // Trailing-slash sources copy the directory's contents rather than a
        // member named after the directory; `--relative` embeds source path
        // components in the destination.
        "rsync" => {
            parsed.has_bool_long("relative")
                || parsed.has_bool_short(b'R')
                || parsed.operands().iter().any(|source| source.ends_with('/'))
        }
        _ => false,
    }
}

fn copy_member_write_ok(destination: &str, source: &str, cwd: &Path, extra: &[PathBuf]) -> bool {
    // A trailing slash changes copy semantics for several of these tools. The
    // caller rejects the shapes where that can happen; do not guess here.
    if source.ends_with('/') {
        return false;
    }
    let Some(name) = Path::new(source).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if matches!(name, "." | "..") {
        return false;
    }
    let Some(destination) = lexical(cwd, destination) else {
        return false;
    };
    let member = destination.join(name);
    match std::fs::symlink_metadata(&member) {
        Ok(meta) if meta.file_type().is_symlink() => return false,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    let Some(member) = member.to_str() else {
        return false;
    };
    write_operand_ok(member, cwd, extra)
}

/// Model copy-like commands whose actual output is DEST/basename(source) when
/// their destination is an existing directory. Reviewing only DEST misses a
/// repository-controlled symlink already occupying that member. Recursive
/// copies into an existing directory are rejected outright for durable grants:
/// the set of members written below DEST is data-dependent, so a durable
/// prefix cannot prove it remains inside the approved roots.
fn copy_like_invocation_ok(
    base: &str,
    parsed: &crate::fileutil::ParsedFileCommand<'_>,
    cwd: &Path,
    extra: &[PathBuf],
) -> bool {
    if !matches!(base, "cp" | "mv" | "install" | "ln" | "rsync") {
        return true;
    }
    // `install -d` creates the operand directories themselves; there is no
    // copy-derived member hidden behind the operands.
    if base == "install" && (parsed.has_bool_long("directory") || parsed.has_bool_short(b'd')) {
        return true;
    }
    let operands = parsed.operands();
    let (destination, sources) = if let Some(target) = parsed.target_directory() {
        (target, operands)
    } else if base == "ln" && operands.len() == 1 {
        (".", operands)
    } else {
        let Some((destination, sources)) = operands.split_last() else {
            return true;
        };
        (*destination, sources)
    };
    if sources.is_empty() {
        return true;
    }
    let Some(destination_full) = lexical(cwd, destination) else {
        return false;
    };
    let destination_is_dir = std::fs::metadata(&destination_full)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    if !destination_is_dir {
        return true;
    }
    if copy_like_recursive(base, parsed) || copy_shape_unmodelled(base, parsed) {
        return false;
    }
    sources
        .iter()
        .all(|source| copy_member_write_ok(destination, source, cwd, extra))
}

fn file_command_invocation_ok(
    words: &[&str],
    spec: crate::fileutil::FileCommandSpec,
    cwd: &Path,
    extra: &[PathBuf],
) -> bool {
    let Some(parsed) = crate::fileutil::parse_file_command(&words[1..], spec) else {
        return false;
    };
    if !parsed
        .path_values()
        .all(|value| write_operand_ok(value, cwd, extra))
    {
        return false;
    }
    if !parsed
        .operands()
        .iter()
        .all(|operand| write_operand_ok(operand, cwd, extra))
    {
        return false;
    }
    // Archive member names, not just `-d`, decide where extracting unzip
    // writes; a symlinked directory already present below the extraction root
    // can redirect those writes outside the approved tree. Durable grants are
    // therefore limited to list/test/stdout forms, which write no filesystem
    // members at all. Any `-d` makes the shape extraction-oriented and asks.
    if program_base(words[0]) == "unzip" {
        let nonextracting = b"ltpvZ".iter().any(|mode| parsed.has_bool_short(*mode));
        if !nonextracting || parsed.has_path_value_short(b'd') {
            return false;
        }
    }
    copy_like_invocation_ok(program_base(words[0]), &parsed, cwd, extra)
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
    let Some(spec) = crate::fileutil::file_command_spec("rsync") else {
        return false;
    };
    file_command_invocation_ok(words, spec, cwd, extra)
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

/// Conservative tail rule for a program with no argv model. A recognized
/// action-path grant may cover operands for that same action, but trailing
/// flags always ask because the CLI may use them to write files, select a
/// mutating method, or invoke extensions. A grant with no recognizable action
/// is the complete positional shape approved by the user, so no extra tail at
/// all is covered. Mutating verbs never ride on a read/other-action grant.
fn default_tail_ok(want: &[&str], tail: &[&str]) -> bool {
    if tail.iter().any(|w| is_flag(w)) {
        return false;
    }
    match first_action_kind(want) {
        ActionKind::Unknown => tail.is_empty(),
        ActionKind::Mutating => true,
        ActionKind::Read | ActionKind::Other => {
            !tail.iter().any(|w| action_kind(w) == ActionKind::Mutating)
        }
    }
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
        | "unzip" | "zip") => crate::fileutil::file_command_spec(base)
            .is_some_and(|spec| file_command_invocation_ok(&all, spec, cwd, extra)),
        // Wrapper programs execute their positional tail. No tail allowlist
        // can make a broad grant for one meaningful, so they always ask.
        "env" | "xargs" => false,
        base if RUNNERS.contains(&base) => package_runner_tail_ok(base, want, tail, cwd, extra),
        base if INTERPRETERS.contains(&base) => interpreter_tail_ok(base, want, tail),
        _ => default_tail_ok(want, tail),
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


/// Stable JSON text for exact-action grants: object keys sort recursively.
/// Every caller-supplied key is significant, including keys that begin with
/// `__nyq_`; internal MCP identity is carried out-of-band instead.
pub(crate) fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap_or_default(), canonical_json(v)))
                .collect();
            parts.sort_unstable();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical_json).collect::<Vec<_>>().join(",")
        ),
        _ => serde_json::to_string(value).unwrap_or_default(),
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn json_value_digest(value: &Value) -> String {
    sha256_hex(&canonical_json(value))
}

/// Registration-time MCP identity and trust state an exact grant binds to.
/// None of this is accepted through the tool's argument object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpGrantContext {
    pub server: String,
    pub tool: String,
    pub schema_digest: String,
    pub trust_digest: String,
}

fn hex_encode(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(hex: &str) -> Option<String> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Option<Vec<u8>> = hex
        .as_bytes()
        .chunks(2)
        .map(|pair| std::str::from_utf8(pair).ok().and_then(|h| u8::from_str_radix(h, 16).ok()))
        .collect();
    String::from_utf8(bytes?).ok()
}

const WEB_SCOPE_PREFIX: &str = "web_fetch_scope:v1:";
const MCP_TOOL_PREFIX: &str = "mcp-tool:v1:";

fn suspicious_url_segment(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "glpat-",
        "xoxb-", "xoxp-", "xoxa-", "sk-", "pat_", "eyj",
    ];
    if PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    if segment.len() < 16
        || !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    let distinct = segment.bytes().collect::<std::collections::BTreeSet<_>>().len();
    let alpha = segment.bytes().any(|b| b.is_ascii_alphabetic());
    let digit = segment.bytes().any(|b| b.is_ascii_digit());
    distinct >= 8 && alpha && digit
}

fn hex_digit(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

/// Decode one URL path segment exactly once into UTF-8, rejecting bytes or
/// artifacts that different HTTP stacks are known to reinterpret as path
/// structure. This is deliberately fail-closed rather than a guess at any one
/// server's normalization order.
fn decode_web_path_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let (byte, encoded) = if bytes[i] == b'%' {
            if i + 2 >= bytes.len() || !hex_digit(bytes[i + 1]) || !hex_digit(bytes[i + 2]) {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            (u8::from_str_radix(hex, 16).ok()?, true)
        } else {
            (bytes[i], false)
        };
        // Separator and dot encodings are ambiguous across proxies/frameworks.
        // Backslash is rejected even unencoded because several routing stacks
        // treat it as a separator. Controls can never be routing semantics nyq
        // can safely compare.
        if (encoded && matches!(byte, b'/' | b'\\' | b'.' | b';'))
            || matches!(byte, b'\\' | b';')
            || byte < 0x20
            || byte == 0x7f
        {
            return None;
        }
        out.push(byte);
        i += if encoded { 3 } else { 1 };
    }
    let decoded = String::from_utf8(out).ok()?;
    if decoded == "." || decoded == ".." {
        return None;
    }
    // `%252e` decodes once to `%2e`; applications that decode again can turn
    // it back into path structure. Treat every complete percent triplet left
    // after one decode as a repeated-encoding artifact.
    let bytes = decoded.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() && hex_digit(bytes[i + 1]) && hex_digit(bytes[i + 2]) {
            return None;
        }
    }
    Some(decoded)
}

/// Canonical decoded path segments. Interior empty segments are rejected:
/// whether `//` is significant is server-specific, so matching it structurally
/// would overstate what nyq knows. A trailing slash is a boundary marker, not
/// a segment.
fn canonical_web_path_segments(path: &str) -> Option<Vec<String>> {
    if path.is_empty() || !path.starts_with('/') || path.len() > 1024 {
        return None;
    }
    let mut raw: Vec<&str> = path.split('/').skip(1).collect();
    if raw.last() == Some(&"") {
        raw.pop();
    }
    let mut out = Vec::with_capacity(raw.len());
    for segment in raw {
        if segment.is_empty() {
            return None;
        }
        out.push(decode_web_path_segment(segment)?);
    }
    Some(out)
}

fn valid_web_scope_url(url: &reqwest::Url) -> Option<(String, String)> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let origin = url.origin();
    if !origin.is_tuple() {
        return None;
    }
    let path = url.path();
    canonical_web_path_segments(path)?;
    Some((origin.ascii_serialization(), path.to_string()))
}

fn parse_web_scope(rule: &str) -> Option<(String, String)> {
    let text = rule.strip_prefix(WEB_SCOPE_PREFIX)?;
    valid_web_scope_url(&reqwest::Url::parse(text).ok()?)
}

/// The durable web scope offered for a fetch: this exact origin plus the
/// deepest directory path prefix of the requested URL. Query strings are not
/// part of the scope. Credential-shaped path segments make the URL ineligible
/// rather than being copied into a durable rule.
pub fn web_fetch_scope_rule(raw: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let path = url.path().to_string();
    let decoded = canonical_web_path_segments(&path)?;
    if decoded.iter().any(|part| suspicious_url_segment(part)) {
        return None;
    }
    let scope_len = if path.ends_with('/') {
        decoded.len()
    } else {
        decoded.len().saturating_sub(1)
    };
    let scope = &decoded[..scope_len];
    let prefix = if scope.is_empty() {
        "/".to_string()
    } else {
        format!("/{}/", scope.join("/"))
    };
    url.set_query(None);
    url.set_fragment(None);
    url.set_path(&prefix);
    valid_web_scope_url(&url)?;
    Some(format!("{WEB_SCOPE_PREFIX}{url}"))
}

/// Whether a `web_fetch_scope:v1:` rule covers `raw`. Scheme, host and port
/// must form the same origin. Paths are compared as canonical decoded segment
/// sequences on segment boundaries; separator, dot-segment, control and
/// repeated-encoding artifacts fail closed. Query strings never widen or
/// narrow the path scope.
pub(crate) fn web_scope_matches(rule: &str, raw: &str) -> bool {
    let Some((origin, prefix)) = parse_web_scope(rule) else {
        return false;
    };
    let Some(scope) = canonical_web_path_segments(&prefix) else {
        return false;
    };
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(candidate) = canonical_web_path_segments(url.path()) else {
        return false;
    };
    url.origin().is_tuple()
        && url.origin().ascii_serialization() == origin
        && candidate.len() >= scope.len()
        && candidate[..scope.len()] == scope[..]
}

/// Human scope text for a valid scoped web rule.
pub(crate) fn web_scope_label(rule: &str) -> Option<String> {
    let (origin, prefix) = parse_web_scope(rule)?;
    Some(format!(
        "`web_fetch` only on {origin} under path prefix `{prefix}` (query strings may vary; redirects outside this origin + path prefix ask again)"
    ))
}

fn mcp_identity_json(mcp: &McpGrantContext, registration_key: &str) -> String {
    canonical_json(&serde_json::json!({
        "mcp": {
            registration_key: mcp.schema_digest,
            "server": mcp.server,
            "tool": mcp.tool,
            "trust": mcp.trust_digest,
        }
    }))
}

fn exact_identity_json(tool: &str, mcp: Option<&McpGrantContext>) -> Option<String> {
    let identity = if crate::tools::mcp_search::is_mcp(tool) {
        let mcp = mcp?;
        serde_json::from_str(&mcp_identity_json(mcp, "schema")).ok()?
    } else if matches!(tool, "web_search" | "subagent") {
        serde_json::json!({"tool": tool})
    } else {
        return None;
    };
    Some(canonical_json(&identity))
}

/// A durable grant for exactly this action, including its complete argument
/// object. The identity is hex-encoded canonical JSON so separators in
/// server or tool names cannot collide; MCP identities also pin the schema
/// and server configuration digest current when the grant is made.
pub fn exact_action_rule(tool: &str, args: &Value, mcp: Option<&McpGrantContext>) -> Option<String> {
    let identity = exact_identity_json(tool, mcp)?;
    let key = crate::grants::grant_key(&crate::config::key_dir()).ok()?;
    let body = format!("nyq/exact-action-args-v1
{}", canonical_json(args));
    let hash = crate::grants::hex(&crate::grants::hmac_sha256(&key, body.as_bytes()));
    Some(format!("exact:v3:{}:{hash}", hex_encode(&identity)))
}

/// Whether an `exact:v3:` rule covers precisely this call. `exact:v1`/`exact:v2` rules
/// predate keyed argument commitments and never match.
pub fn exact_action_matches(
    rule: &str,
    tool: &str,
    args: &Value,
    mcp: Option<&McpGrantContext>,
) -> bool {
    exact_action_rule(tool, args, mcp).is_some_and(|r| r == rule)
}

/// A durable grant for this MCP tool with any arguments. Unlike a bare
/// `mcp__server__tool` glob, the durable identity is structural and pinned to
/// the complete registration digest and effective server-configuration digest.
/// Changing a description, schema, annotation, metadata or server configuration
/// therefore makes the rule stop matching.
pub fn mcp_tool_any_rule(mcp: &McpGrantContext) -> String {
    let identity = mcp_identity_json(mcp, "registration");
    format!("{MCP_TOOL_PREFIX}{}", hex_encode(&identity))
}

/// Whether an `mcp-tool:v1:` rule covers this tool registration. Arguments are
/// deliberately irrelevant; everything that identifies the exposed tool is not.
pub fn mcp_tool_any_matches(rule: &str, tool: &str, mcp: Option<&McpGrantContext>) -> bool {
    crate::tools::mcp_search::is_mcp(tool)
        && mcp.is_some_and(|mcp| mcp_tool_any_rule(mcp) == rule)
}

pub(crate) fn mcp_tool_rule_identity(rule: &str) -> Option<(String, String)> {
    let hex = rule.strip_prefix(MCP_TOOL_PREFIX)?;
    let json = hex_decode(hex)?;
    let value: Value = serde_json::from_str(&json).ok()?;
    let mcp = value.get("mcp")?;
    let server = mcp.get("server").and_then(Value::as_str)?.to_string();
    let tool = mcp.get("tool").and_then(Value::as_str)?.to_string();
    let object = mcp.as_object()?;
    (object.len() == 4
        && !server.is_empty()
        && !tool.is_empty()
        && mcp.get("registration").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && mcp.get("trust").and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
    .then_some((server, tool))
}

pub(crate) fn exact_rule_identity(rule: &str) -> Option<String> {
    let rest = rule.strip_prefix("exact:v3:")?;
    let (hex, _) = rest.rsplit_once(':')?;
    let json = hex_decode(hex)?;
    let value: Value = serde_json::from_str(&json).ok()?;
    if let Some(mcp) = value.get("mcp") {
        let server = mcp.get("server").and_then(Value::as_str)?;
        let tool = mcp.get("tool").and_then(Value::as_str)?;
        return Some(format!("mcp:{server}:{tool}"));
    }
    value.get("tool").and_then(Value::as_str).map(str::to_string)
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
        if crate::gitpush::command_shape(cmd) != crate::gitpush::PushCommandShape::None {
            return None;
        }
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
        return web_fetch_scope_rule(url);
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

/// A URL as parsed (lowercase host, explicit path).
pub(crate) fn normalize_url(url: &str) -> Option<String> {
    let mut u = reqwest::Url::parse(url).ok()?;
    // Capability URLs often carry an opaque bearer token as a path segment.
    // Keep the ordinary hierarchical repository prefix (`/owner/repo/...`),
    // but truncate at the first segment that is shaped like a credential.
    // Userinfo is handled separately by callers; an SSH username such as
    // `git@` is not a credential and is never treated as one here.
    let segments: Vec<String> = u
        .path_segments()
        .map(|parts| parts.map(str::to_string).collect())
        .unwrap_or_default();
    if let Some(cut) = segments.iter().position(|part| suspicious_url_segment(part)) {
        // URL path positions include a leading empty segment for `/`. Keep at
        // least the leading slash and any ordinary repository hierarchy before
        // the capability-shaped segment.
        let kept = segments[..cut].join("/");
        u.set_path(&kept);
    }
    Some(u.to_string())
}

/// How a rule reads in the approval menu.
pub fn rule_label(rule: &str) -> String {
    if let Some((argv, _, _)) = bash_exact_binding(rule) {
        let shown = argv
            .iter()
            .map(|w| crate::task::shell_quote(w))
            .collect::<Vec<_>>()
            .join(" ");
        return format!("`{shown}` exactly (same workspace and resolved executable; any change asks again)");
    }
    if let Some(p) = rule.strip_prefix("bash:") {
        let words: Vec<&str> = p.split_whitespace().collect();
        let base = words.first().map(|w| program_base(w)).unwrap_or("");
        if modelled_tail_program(base) {
            return format!("`{p} …`");
        }
        return match first_action_kind(&words) {
            ActionKind::Unknown => {
                format!("`{p}` exactly (extra arguments or flags ask again)")
            }
            _ => format!("`{p} …` (same action path; extra flags ask again)"),
        };
    }
    if rule.starts_with(MCP_TOOL_PREFIX) {
        if let Some((server, tool)) = mcp_tool_rule_identity(rule) {
            return format!(
                "MCP tool `{tool}` on server `{server}` with any arguments (pinned to the current registration and server configuration; any change asks again)"
            );
        }
        return "an MCP tool with any arguments (pinned registration)".into();
    }
    if rule.starts_with(WEB_SCOPE_PREFIX) {
        if let Some(label) = web_scope_label(rule) {
            return label;
        }
        return "`web_fetch` scoped to one origin + path prefix".into();
    }
    if rule.starts_with("exact:v3:") {
        if let Some(identity) = exact_rule_identity(rule) {
            return format!("this exact `{identity}` call (same arguments and schema; any change asks again)");
        }
        return "this exact action (same arguments; any change asks again)".into();
    }
    if crate::tools::mcp_search::is_mcp(rule) {
        return format!("`{rule}` with any arguments");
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
/// push with the repo's secrets, test/build tools import repository-selected
/// hooks and build scripts, direnv runs `.envrc` on `cd`, editors run task
/// configuration, package managers read repository-controlled manifests and
/// rc files, and `.nyq/permissions.json` is the session's own rule set.
///
/// The table is data-driven glob matching over the workspace-relative path.
/// Patterns are matched at the root and at any depth so nested checkouts and
/// sub-crates count. Matching lowercases ASCII first; that is deliberately
/// conservative on case-sensitive filesystems and correct on case-insensitive
/// ones. It cannot distinguish ordinary source from code a later test may
/// execute, so framework-specific auto-entry points are covered even though
/// no finite list can make every source write safe.
const EXECUTION_SINK_GLOBS: &[&str] = &[
    // Existing CI/editor/session control surfaces.
    ".github/workflows/**", "**/.github/workflows/**",
    ".github/actions/**", "**/.github/actions/**",
    ".gitea/workflows/**", "**/.gitea/workflows/**",
    ".gitea/actions/**", "**/.gitea/actions/**",
    ".forgejo/workflows/**", "**/.forgejo/workflows/**",
    ".circleci/**", "**/.circleci/**",
    ".vscode/**", "**/.vscode/**", ".idea/**", "**/.idea/**",
    ".nyq/**", "**/.nyq/**",
    ".cargo/config", "**/.cargo/config", ".cargo/config.toml", "**/.cargo/config.toml",
    "jenkinsfile", "**/jenkinsfile", "makefile", "**/makefile",
    "justfile", "**/justfile", "package.json", "**/package.json",
    "agents.md", "**/agents.md", "azure-pipelines.yml", "**/azure-pipelines.yml",
    "bitbucket-pipelines.yml", "**/bitbucket-pipelines.yml",
    ".envrc", "**/.envrc", ".exrc", "**/.exrc", ".gdbinit", "**/.gdbinit",
    ".lldbinit", "**/.lldbinit", ".gitlab-ci.yml", "**/.gitlab-ci.yml",
    ".gitattributes", "**/.gitattributes", ".gitmodules", "**/.gitmodules",
    ".npmrc", "**/.npmrc", "rust-toolchain", "**/rust-toolchain",
    "rust-toolchain.toml", "**/rust-toolchain.toml",
    // Python test/build entry points.
    "conftest.py", "**/conftest.py", "pytest.ini", "**/pytest.ini",
    "pyproject.toml", "**/pyproject.toml", "setup.py", "**/setup.py",
    "setup.cfg", "**/setup.cfg", "tox.ini", "**/tox.ini", "noxfile.py", "**/noxfile.py",
    // Rust build scripts, manifest-selected build dependencies/patches/sources,
    // and lockfile-selected executable dependency code.
    "build.rs", "**/build.rs", "cargo.toml", "**/cargo.toml", "cargo.lock", "**/cargo.lock",
    // JavaScript package-manager execution and patch hooks.
    ".yarnrc.yml", "**/.yarnrc.yml", ".yarn/**", "**/.yarn/**",
    ".pnpmfile.cjs", "**/.pnpmfile.cjs",
    // Containers and development environments.
    ".devcontainer/**", "**/.devcontainer/**",
    "docker-compose*.yml", "**/docker-compose*.yml",
    "docker-compose*.yaml", "**/docker-compose*.yaml",
    "dockerfile*", "**/dockerfile*",
    // Git/task runners and hook managers.
    "lefthook.yml", "**/lefthook.yml", ".husky/**", "**/.husky/**",
    ".pre-commit-config.yaml", "**/.pre-commit-config.yaml",
    ".pre-commit-config.yml", "**/.pre-commit-config.yml",
    "taskfile.yml", "**/taskfile.yml", "taskfile.yaml", "**/taskfile.yaml",
    // Go/Ruby/version-manager/Nix entry points. go.mod/go.sum are covered
    // wholesale because replace directives select executable module code.
    "go.mod", "**/go.mod", "go.sum", "**/go.sum",
    "gemfile", "**/gemfile", "rakefile", "**/rakefile",
    ".mise.toml", "**/.mise.toml", ".tool-versions", "**/.tool-versions",
    "flake.nix", "**/flake.nix", "shell.nix", "**/shell.nix", "default.nix", "**/default.nix",
    // Gradle, CMake, Meson, Bazel, Maven and Composer entry points: routine
    // builds resolve repository-selected executable logic from these files.
    "build.gradle*", "**/build.gradle*", "settings.gradle*", "**/settings.gradle*",
    "gradle.properties", "**/gradle.properties", "gradle/wrapper/*", "**/gradle/wrapper/*",
    "cmakelists.txt", "**/cmakelists.txt", "*.cmake", "**/*.cmake",
    "meson.build", "**/meson.build", "meson_options.txt", "**/meson_options.txt",
    "build", "**/build", "build.*", "**/build.*", "workspace", "**/workspace", "workspace.*", "**/workspace.*", "module.bazel", "**/module.bazel",
    ".bazelrc", "**/.bazelrc", "pom.xml", "**/pom.xml", ".mvn/**", "**/.mvn/**",
    "composer.json", "**/composer.json", "mise.toml", "**/mise.toml",
];

fn execution_sink_globs() -> &'static globset::GlobSet {
    static GLOBS: std::sync::LazyLock<globset::GlobSet> = std::sync::LazyLock::new(|| {
        let mut builder = globset::GlobSetBuilder::new();
        for pattern in EXECUTION_SINK_GLOBS {
            builder.add(
                globset::GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .expect("execution sink glob must compile"),
            );
        }
        builder.build().expect("execution sink glob set must compile")
    });
    &GLOBS
}

/// `rel` is the path relative to the workspace root.
fn elevated_write_sink(rel: &Path) -> bool {
    let path = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("/");
    !path.is_empty() && execution_sink_globs().is_match(path)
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
        match full.ancestors().find_map(|a| {
            crate::winpath::canonicalize(a).ok().map(|real| {
                #[cfg(windows)]
                let real = crate::winpath::long_path(&real).unwrap_or(real);
                (a, real)
            })
        }) {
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
    crate::winpath::validate_path(&full).ok()?;
    Some(full)
}

/// Whether `full` stays inside `root`, including through symlinks on the existing prefix.
fn covers(root: &Path, full: &Path) -> bool {
    let canon = crate::winpath::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    // Resolve the existing prefix (symlinks, and spellings such as macOS's
    // /var vs /private/var), keep the not-yet-existing tail, then compare.
    match full
        .ancestors()
        .find_map(|a| crate::winpath::canonicalize(a).ok().map(|real| (a, real)))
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
        return allowed.iter().any(|r| {
            if web_scope_matches(r, norm.as_deref().unwrap_or(url)) {
                return true;
            }
            let Some(p) = r.strip_prefix("web_fetch:") else {
                return false;
            };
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
    use proptest::{prop_assert, prop_assert_eq};
    use proptest::strategy::Strategy;
    use serde_json::json;
    use super::*;

    fn bash_exact_rule(cmd: &str) -> Option<String> {
        let cwd = std::env::current_dir().ok()?;
        bash_exact_rule_in(cmd, &cwd)
    }

    const EXACT_TEST_CHARS: &[char] = &[
        'a', 'Z', '0', ' ', '\t', '\'', '"', '\\', '$', '`', '*', '?', '[', ']', '{', '}',
        '~', '%', '=', ':', '/', '\n', '\r', 'é', '☃', '中', '.', '+', '_',
    ];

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
        // An unmodelled bare-program rule is the exact approved shape, not a
        // license for unknown flags. `ls src` can be granted as its own shape.
        assert!(!bash_matches("ls", "ls -la"));
        assert!(bash_matches("ls", "ls"));
        assert!(bash_matches("ls src", "ls src"));
        assert!(!bash_matches("ls src", "ls src -la"));
        assert!(!bash_matches("ls", "lsof"));
        assert!(bash_matches("rm -rf", "rm -rf dir"));
        assert!(!bash_matches("rm -rf", "rm dir"));
        // Even a manually written flag-shaped unmodelled rule is exact: an
        // extra operand is outside what was approved.
        assert!(!bash_matches("ls -la", "ls -la src"));
        assert!(!bash_matches("ls -la", "ls src"));
        assert!(!bash_matches("git -C", "git status"));
        assert!(!bash_matches("git -C", "git -C elsewhere status"));
        assert!(!bash_matches("git -C safe status", "git -C safe status"));
        assert!(!bash_matches("", "anything"));
    }

    #[test]
    fn multi_action_cli_grants_stay_on_the_approved_action() {
        let p = |c: &str| bash_prefix(c);
        assert_eq!(p("gh pr list").as_deref(), Some("gh pr list"));
        assert_eq!(p("gh pr merge --admin"), None);
        assert_eq!(
            p("aws ec2 describe-instances").as_deref(),
            Some("aws ec2 describe-instances")
        );
        assert_eq!(
            p("gcloud compute instances list").as_deref(),
            Some("gcloud compute instances list")
        );
        assert_eq!(
            p("docker container ls").as_deref(),
            Some("docker container ls")
        );
        assert_eq!(
            p("terraform workspace list").as_deref(),
            Some("terraform workspace list")
        );
        assert_eq!(
            p("npm config get registry").as_deref(),
            Some("npm config get")
        );
        // Unmodelled trailing flags are not scopeable: once-only approval is safe.
        assert_eq!(p("gh pr list --json number"), None);
        assert_eq!(p("terraform plan -out=tfplan"), None);

        assert!(bash_matches("gh pr list", "gh pr list"));
        for cmd in [
            "gh pr merge",
            "gh pr merge --admin",
            "gh pr close 123",
            "gh pr checkout 123",
            "gh pr review --approve",
            "gh pr comment 123 --body x",
        ] {
            assert!(!bash_matches("gh pr list", cmd), "{cmd}");
        }
        assert!(!bash_matches("gh pr list", "gh pr list --json number"));
        assert!(!bash_matches("kubectl get", "kubectl get delete"));
        assert!(!bash_matches(
            "docker container ls",
            "docker container ls rm"
        ));
        assert!(!bash_matches(
            "terraform workspace list",
            "terraform workspace list delete"
        ));
        assert!(bash_matches("npm config get", "npm config get registry"));
        assert!(!bash_matches("npm config get", "npm config set registry x"));

        // With no recognizable action verb the complete positional shape is the grant.
        assert_eq!(
            p("vendorcli alpha beta").as_deref(),
            Some("vendorcli alpha beta")
        );
        assert!(bash_matches("vendorcli alpha beta", "vendorcli alpha beta"));
        assert_eq!(
            p("vendorcli alpha beta gamma delta epsilon").as_deref(),
            Some("vendorcli alpha beta gamma delta epsilon")
        );
        assert!(bash_matches(
            "vendorcli alpha beta gamma delta epsilon",
            "vendorcli alpha beta gamma delta epsilon"
        ));
        assert!(!bash_matches(
            "vendorcli alpha beta gamma delta epsilon",
            "vendorcli alpha beta gamma delta"
        ));
        assert!(!bash_matches(
            "vendorcli alpha beta",
            "vendorcli alpha beta gamma"
        ));
        assert!(!bash_matches(
            "vendorcli alpha beta",
            "vendorcli alpha beta --verbose"
        ));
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
                    "cp evil.txt --target-dir=.git",
                    "cp evil.txt --target=.git",
                    "cp evil.txt -rt .git",
                    "cp evil.txt -rt.git",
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
                &[
                    "unzip archive.zip -l",
                    "unzip archive.zip -t",
                    "unzip archive.zip -p",
                    "unzip archive.zip -v",
                    "unzip archive.zip -Z",
                ][..],
                &[
                    "unzip archive.zip",
                    "unzip archive.zip -d out",
                    "unzip archive.zip -l -d out",
                    "unzip archive.zip -d .git",
                    "unzip archive.zip -d /tmp/x",
                ][..],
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

    #[cfg(unix)]
    #[test]
    fn copy_into_directory_grants_reject_destination_member_symlinks() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        std::fs::write(cwd.join("evil.txt"), "payload").unwrap();
        std::fs::write(cwd.join("inside-target"), "original").unwrap();
        std::fs::create_dir(cwd.join("out")).unwrap();
        // Even a symlink that stays inside the workspace is write-through:
        // cp replaces the target's bytes while the member remains a symlink.
        std::os::unix::fs::symlink("../inside-target", cwd.join("out/evil.txt")).unwrap();
        for (grant, cmd) in [
            ("cp evil.txt", "cp evil.txt out"),
            ("cp evil.txt", "cp evil.txt -t out"),
            ("cp evil.txt", "cp evil.txt --target-dir=out"),
            ("mv evil.txt", "mv evil.txt out"),
            ("install evil.txt", "install evil.txt out"),
            ("ln evil.txt", "ln evil.txt out"),
            ("rsync evil.txt", "rsync evil.txt out"),
        ] {
            assert!(!bash_matches_in(grant, cmd, cwd, &[]), "{grant} ~ {cmd}");
        }

        std::fs::remove_file(cwd.join("out/evil.txt")).unwrap();
        for cmd in [
            "cp evil.txt out",
            "cp evil.txt -t out",
            "cp evil.txt --target-dir=out",
            "cp evil.txt --target=out",
            "cp evil.txt -vt out",
        ] {
            assert!(bash_matches_in("cp evil.txt", cmd, cwd, &[]), "{cmd}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unzip_extraction_grants_fail_closed_below_symlinked_roots() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        std::fs::create_dir(cwd.join("out")).unwrap();
        std::fs::create_dir(cwd.join("target")).unwrap();
        std::os::unix::fs::symlink(cwd.join("target"), cwd.join("out/link")).unwrap();
        std::fs::write(
            cwd.join("archive.zip"),
            "not a real zip; review is argv-only",
        )
        .unwrap();
        assert!(!bash_matches_in(
            "unzip archive.zip",
            "unzip archive.zip -d out",
            cwd,
            &[]
        ));
        assert!(bash_matches_in(
            "unzip archive.zip",
            "unzip archive.zip -l",
            cwd,
            &[]
        ));
        assert_eq!(
            bash_prefix("unzip archive.zip -l").as_deref(),
            Some("unzip archive.zip")
        );
        assert!(bash_prefix("unzip archive.zip").is_none());
        assert!(bash_prefix("unzip archive.zip -d out").is_none());
    }

    #[test]
    fn recursive_copy_into_existing_directory_fails_closed_for_grants() {
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path();
        std::fs::create_dir(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src/file"), "payload").unwrap();
        std::fs::create_dir(cwd.join("out")).unwrap();
        for (grant, cmd) in [
            ("cp -r src", "cp -r src out"),
            ("cp --recursive src", "cp --recursive src out"),
            ("rsync -a src", "rsync -a src out"),
        ] {
            assert!(!bash_matches_in(grant, cmd, cwd, &[]), "{grant} ~ {cmd}");
        }
        // A recursive copy to a destination that does not yet exist writes only
        // the reviewed destination tree itself, so that form can still match.
        assert!(bash_matches_in("cp -r src", "cp -r src newdest", cwd, &[]));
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
    fn exact_bash_rules_are_lossless_argv() {
        let rule = bash_exact_rule("git commit -m 'x --amend'").unwrap();
        assert!(rule.starts_with("bash:=v4:"), "{rule}");
        assert_eq!(
            bash_exact_words(&rule),
            Some(vec!["git".into(), "commit".into(), "-m".into(), "x --amend".into()])
        );
        assert!(bash_exact_matches(&rule, "git commit -m 'x --amend'"));
        assert!(bash_exact_matches(&rule, "git commit -m \"x --amend\""));
        assert!(!bash_exact_matches(&rule, "git commit -m x --amend"));
        assert!(!bash_exact_matches(&rule, "git commit -m 'x --amend' extra"));

        let empty = bash_exact_rule("printf 'a b' ''").unwrap();
        assert!(empty.starts_with("bash:=v4:"), "{empty}");
        assert!(bash_exact_matches(&empty, "printf 'a b' ''"));
        assert!(!bash_exact_matches(&empty, "printf a b"));
        assert!(!bash_exact_matches(&empty, "printf 'a b'"));

        let glob = bash_exact_rule("git log '*.rs'").unwrap();
        assert!(bash_exact_matches(&glob, "git log '*.rs'"));
        assert!(!bash_exact_matches(&glob, "git log *.rs"));
        assert!(bash_exact_rule("git log *.rs").is_none());
        assert!(bash_exact_rule("printf 'a\nb'").is_none());

        // The lossy v1 spelling never matches, even for the command it used
        // to cover; malformed v2 JSON fails closed too.
        assert!(!bash_exact_matches(
            "bash:=git commit -m x --amend",
            "git commit -m x --amend"
        ));
        assert!(!bash_exact_matches(
            r#"bash:=v2:["unterminated"#,
            "unterminated"
        ));
    }

    #[test]
    fn exact_bash_rules_never_apply_through_cmd_fallback() {
        let cwd = std::env::current_dir().unwrap();
        let rule = bash_exact_rule_for_shell("echo %PATH%", &cwd, false).unwrap();
        assert!(rule.starts_with("bash:=v4:"), "{rule}");
        assert!(bash_exact_rule_for_shell("echo %PATH%", &cwd, true).is_none());
        assert!(bash_exact_matches_for_shell(&rule, "echo %PATH%", &cwd, false));
        assert!(!bash_exact_matches_for_shell(&rule, "echo %PATH%", &cwd, true));
    }

    #[test]
    fn exact_bash_rules_bind_workspace_and_executable_resolution() {
        let cwd = std::env::current_dir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let rule = bash_exact_rule_in("echo hello", &cwd).unwrap();
        assert!(bash_exact_matches_in(&rule, "echo hello", &cwd));
        assert!(
            !bash_exact_matches_in(&rule, "echo hello", other.path()),
            "the same argv in another workspace must not match"
        );
        let (argv, program, workspace) = bash_exact_binding(&rule).unwrap();
        assert_eq!(argv, ["echo", "hello"]);
        assert!(program.ends_with("/echo") || program.ends_with("\\echo.exe"), "{program}");
        assert_eq!(workspace, crate::grants::workspace_key(&cwd));
    }

    #[cfg(unix)]
    #[test]
    fn exact_bash_rules_detect_same_path_executable_mutation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Scripts are granted by pinning both their interpreter and script.
        let scripted = bash_exact_rule_in("./tool", dir.path()).unwrap();
        assert!(bash_exact_matches_in(&scripted, "./tool", dir.path()));

        std::fs::write(&tool, b"not a script").unwrap();
        assert!(!bash_exact_matches_in(&scripted, "./tool", dir.path()));
        let rule = bash_exact_rule_in("./tool", dir.path()).unwrap();
        assert!(bash_exact_matches_in(&rule, "./tool", dir.path()));
        std::fs::write(&tool, b"not a script, mutated").unwrap();
        assert!(!bash_exact_matches_in(&rule, "./tool", dir.path()));
    }

    #[test]
    fn launcher_fingerprint_includes_ancestor_user_and_global_config() {
        use std::collections::HashMap;
        use std::ffi::OsString;
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let root = t.path().join("repo");
        let cwd = root.join("crates/member");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        fn fp(
            cwd: &std::path::Path,
            home: &std::path::Path,
            env: &HashMap<&'static str, OsString>,
        ) -> String {
            workspace_config_fingerprint_with(cwd, Some(home), &|name| env.get(name).cloned()).unwrap()
        }
        let mut env = HashMap::new();
        let base = fp(&cwd, &home, &env);

        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(root.join(".cargo/config.toml"), "[build]\n").unwrap();
        let cargo_parent = fp(&cwd, &home, &env);
        assert_ne!(base, cargo_parent);

        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        std::fs::write(home.join(".cargo/config.toml"), "[build]\n").unwrap();
        assert_ne!(cargo_parent, fp(&cwd, &home, &env));

        env.insert("CARGO_HOME", OsString::from(t.path().join("cargo-home")));
        let cargo_env = fp(&cwd, &home, &env);
        assert_ne!(cargo_parent, cargo_env);
        env.insert("CARGO_HOME", OsString::from(t.path().join("other-cargo-home")));
        assert_ne!(cargo_env, fp(&cwd, &home, &env));

        std::fs::write(home.join(".npmrc"), "save-exact=true\n").unwrap();
        let npm_user = fp(&cwd, &home, &env);
        assert_ne!(cargo_env, npm_user);
        std::fs::write(home.join(".npmrc"), "save-exact=false\n").unwrap();
        assert_ne!(npm_user, fp(&cwd, &home, &env));

        std::fs::write(root.join(".npmrc"), "audit=false\n").unwrap();
        assert_ne!(npm_user, fp(&cwd, &home, &env));
        std::fs::write(root.join(".nvmrc"), "20\n").unwrap();
        assert_ne!(npm_user, fp(&cwd, &home, &env));
        std::fs::write(root.join(".tool-versions"), "nodejs 20\n").unwrap();
        assert_ne!(npm_user, fp(&cwd, &home, &env));

        let global = t.path().join("global npmrc");
        std::fs::write(&global, "fund=false\n").unwrap();
        env.insert("NPM_CONFIG_GLOBALCONFIG", OsString::from(&global));
        let npm_global = fp(&cwd, &home, &env);
        assert_ne!(npm_user, npm_global);
        std::fs::write(&global, "fund=true\n").unwrap();
        assert_ne!(npm_global, fp(&cwd, &home, &env));

        std::fs::write(root.join(".yarnrc.yml"), "yarnPath: .yarn/releases/yarn.js\n").unwrap();
        let yarn = fp(&cwd, &home, &env);
        assert_ne!(npm_global, yarn);
        std::fs::write(root.join(".yarnrc.yml"), "yarnPath: .yarn/releases/other.js\n").unwrap();
        assert_ne!(yarn, fp(&cwd, &home, &env));
        std::fs::write(root.join(".pnpmfile.cjs"), "module.exports = {}\n").unwrap();
        assert_ne!(yarn, fp(&cwd, &home, &env));
        env.insert("RUSTUP_TOOLCHAIN", OsString::from("stable"));
        let toolchain = fp(&cwd, &home, &env);
        assert_ne!(yarn, toolchain);
        env.insert("NODE_OPTIONS", OsString::from("--require ./hook.js"));
        assert_ne!(toolchain, fp(&cwd, &home, &env));
    }

    #[test]
    fn object_identity_detects_directory_replacement_at_the_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let first = object_identity(&workspace, false).unwrap();
        let aside = dir.path().join("aside");
        std::fs::rename(&workspace, &aside).unwrap();
        std::fs::create_dir(&workspace).unwrap();
        let second = object_identity(&workspace, false).unwrap();
        assert_ne!(first, second);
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
        for plain in ["src/main.rs", ".github/dependabot.yml"] {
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
    fn exact_action_rules_bind_identity_arguments_and_schema() {
        use serde_json::json;
        let args = json!({"query":"rust security", "n": 2});
        let rule = exact_action_rule("web_search", &args, None).unwrap();
        assert!(rule.starts_with("exact:v3:"));
        assert!(exact_action_matches(&rule, "web_search", &args, None));
        assert!(!exact_action_matches(&rule, "web_search", &json!({"query":"rust security"}), None));
        assert!(!exact_action_matches(&rule, "web_fetch", &args, None));
        let sub = json!({"mode":"general", "task":"inspect"});
        let sub_rule = exact_action_rule("subagent", &sub, None).unwrap();
        assert!(!exact_action_matches(
            &sub_rule,
            "subagent",
            &json!({"mode":"general", "task":"publish"}),
            None
        ));

        let ctx = McpGrantContext {
            server: "docs".into(),
            tool: "read".into(),
            schema_digest: "schema-a".into(),
            trust_digest: "trust-a".into(),
        };
        let mcp = json!({"path":"x"});
        let mrule = exact_action_rule("mcp__docs__read", &mcp, Some(&ctx)).unwrap();
        assert!(exact_action_matches(&mrule, "mcp__docs__read", &mcp, Some(&ctx)));
        // The display alias is deliberately not part of the durable identity.
        assert!(exact_action_matches(&mrule, "mcp__other__read", &mcp, Some(&ctx)));
        // User-controlled nyq-looking keys are significant at every depth.
        let attacker_key = json!({"path":"x", "nested": {"__nyq_mode":"publish"}});
        assert!(!exact_action_matches(&mrule, "mcp__docs__read", &attacker_key, Some(&ctx)));
        // Schema and trust changes invalidate the durable grant.
        for changed in [
            McpGrantContext { schema_digest: "schema-b".into(), ..ctx.clone() },
            McpGrantContext { trust_digest: "trust-b".into(), ..ctx.clone() },
        ] {
            assert!(!exact_action_matches(&mrule, "mcp__docs__read", &mcp, Some(&changed)));
        }
        // Separators cannot make distinct structured identities collide.
        let split = McpGrantContext { server: "a:b".into(), tool: "c".into(), ..ctx.clone() };
        let joined = McpGrantContext { server: "a".into(), tool: "b:c".into(), ..ctx.clone() };
        assert_ne!(
            exact_action_rule("mcp__x__y", &mcp, Some(&split)),
            exact_action_rule("mcp__x__y", &mcp, Some(&joined))
        );
    }

    #[test]
    fn scoped_web_fetch_rules_bind_origin_and_path_prefix() {
        let rule = web_fetch_scope_rule("https://Example.com:443/docs/guide/page?x=1#frag").unwrap();
        assert_eq!(rule, "web_fetch_scope:v1:https://example.com/docs/guide/");
        assert!(rule_label(&rule).contains("https://example.com"));
        assert!(rule_label(&rule).contains("/docs/guide/"));
        for url in [
            "https://example.com/docs/guide/",
            "https://example.com/docs/guide/page?x=2",
            "https://EXAMPLE.com/docs/guide/deeper/page#frag",
        ] {
            assert!(web_scope_matches(&rule, url), "{url}");
        }
        for url in [
            "https://example.com/docs/",
            "https://example.com/docs/guide2/page",
            "https://sub.example.com/docs/guide/page",
            "http://example.com/docs/guide/page",
            "https://example.com:8443/docs/guide/page",
            "https://user@example.com/docs/guide/page",
        ] {
            assert!(!web_scope_matches(&rule, url), "{url}");
        }
        assert_eq!(
            web_fetch_scope_rule("https://example.com/docs").as_deref(),
            Some("web_fetch_scope:v1:https://example.com/")
        );
        assert!(web_fetch_scope_rule("https://example.com/ghp_0123456789abcdef/x").is_none());
        assert!(web_fetch_scope_rule("ftp://example.com/docs/").is_none());

        let cwd = std::path::Path::new("/workspace");
        let allowed: HashSet<String> = [rule.clone()].into();
        assert!(is_allowed(
            &allowed,
            "web_fetch",
            &serde_json::json!({"url":"https://example.com/docs/guide/page?q=1"}),
            cwd
        ));
        assert!(!is_allowed(
            &allowed,
            "web_fetch",
            &serde_json::json!({"url":"https://example.com/other/page"}),
            cwd
        ));
    }

    #[test]
    fn scoped_web_fetch_rejects_encoding_normalization_escapes() {
        let rule = web_fetch_scope_rule("https://example.com/docs/guide/page").unwrap();
        for url in [
            "https://example.com/docs/guide/%2e%2e%2f%2e%2e%2fadmin",
            "https://example.com/docs/guide/%2Fadmin",
            "https://example.com/docs/guide/%5c..%5cadmin",
            "https://example.com/docs/guide/%5C..%5Cadmin",
            "https://example.com/docs/guide/%2E%2E/admin",
            "https://example.com/docs/guide/a%2eb",
            "https://example.com/docs/guide/%252e%252e/admin",
            "https://example.com/docs/guide/..;x/admin",
            "https://example.com/docs/guide/..;/admin",
            "https://example.com/docs/guide/.;/admin",
            "https://example.com/docs/guide/..%3bx/admin",
            "https://example.com/docs/guide/..%3B/admin",
            "https://example.com/docs/guide/%ff",
            "https://example.com/docs/guide/a%",
            "https://example.com/docs/guide//admin",
            "https://example.com/docs/guide/../admin",
            "https://example.com/docs/guide-evil/page",
        ] {
            assert!(!web_scope_matches(&rule, url), "{url}");
        }
        for raw in [
            "https://example.com/docs/%2f/x",
            "https://example.com/docs/%5c/x",
        ] {
            assert!(web_fetch_scope_rule(raw).is_none(), "{raw}");
        }

        let encoded = web_fetch_scope_rule("https://example.com/docs/%61/page").unwrap();
        assert_eq!(
            encoded,
            "web_fetch_scope:v1:https://example.com/docs/a/"
        );
        assert!(web_scope_matches(&encoded, "https://example.com/docs/a/other"));
        assert!(web_scope_matches(&encoded, "https://example.com/docs/%61/other"));
        assert!(!web_scope_matches(&encoded, "https://example.com/docs/ab/other"));

        // A hand-written scope without a trailing slash is still a segment
        // prefix, never a byte prefix over the next sibling segment.
        let manual = "web_fetch_scope:v1:https://example.com/docs";
        assert!(web_scope_matches(manual, "https://example.com/docs"));
        assert!(web_scope_matches(manual, "https://example.com/docs/page"));
        assert!(!web_scope_matches(manual, "https://example.com/docs-evil"));
    }

    #[test]
    fn mcp_any_argument_rules_bind_registration_and_trust_identity() {
        use serde_json::json;
        let ctx = McpGrantContext {
            server: "docs".into(),
            tool: "read".into(),
            schema_digest: "schema-a".into(),
            trust_digest: "trust-a".into(),
        };
        let rule = mcp_tool_any_rule(&ctx);
        assert!(rule.starts_with("mcp-tool:v1:"));
        assert!(mcp_tool_any_matches(&rule, "mcp__docs__read", Some(&ctx)));
        // Arguments are deliberately free for this separate grant kind.
        assert!(mcp_tool_any_matches(&rule, "mcp__docs__read", Some(&ctx)));
        assert_ne!(rule, exact_action_rule("mcp__docs__read", &json!({"path":"x"}), Some(&ctx)).unwrap());
        // A display-name alias does not matter, but the structured server/tool does.
        assert!(mcp_tool_any_matches(&rule, "mcp__alias__read", Some(&ctx)));
        for changed in [
            McpGrantContext { server: "other".into(), ..ctx.clone() },
            McpGrantContext { tool: "write".into(), ..ctx.clone() },
            McpGrantContext { schema_digest: "schema-b".into(), ..ctx.clone() },
            McpGrantContext { trust_digest: "trust-b".into(), ..ctx.clone() },
        ] {
            assert!(
                !mcp_tool_any_matches(&rule, "mcp__docs__read", Some(&changed)),
                "{changed:?}"
            );
        }
        assert!(!mcp_tool_any_matches(&rule, "web_fetch", Some(&ctx)));
        let mut permissions = crate::permissions::Permissions::default();
        permissions.allow.push(rule.clone());
        let session = HashSet::new();
        let cwd = std::path::Path::new("/workspace");
        assert_eq!(
            permissions.decide_in_with_exact(
                &session,
                "mcp__docs__read",
                &json!({"path":"different"}),
                cwd,
                &[],
                true,
                crate::permissions::Mode::Ask,
                Some(&ctx),
            ),
            crate::permissions::Decision::Run
        );
        let changed = McpGrantContext { schema_digest: "schema-b".into(), ..ctx.clone() };
        assert_eq!(
            permissions.decide_in_with_exact(
                &session,
                "mcp__docs__read",
                &json!({"path":"different"}),
                cwd,
                &[],
                true,
                crate::permissions::Mode::Ask,
                Some(&changed),
            ),
            crate::permissions::Decision::Ask { forced: None }
        );
        assert!(rule_label(&rule).contains("any arguments"));
        assert!(rule_label(&rule).contains("`read`"));
        assert!(rule_label(&rule).contains("`docs`"));
        assert_eq!(
            mcp_tool_rule_identity(&rule),
            Some(("docs".into(), "read".into()))
        );
        assert_eq!(mcp_tool_rule_identity("mcp-tool:v1:not-hex"), None);
    }

    #[test]
    fn malformed_scoped_rules_are_dropped_on_load() {
        let good_web = web_fetch_scope_rule("https://example.com/docs/page").unwrap();
        let ctx = McpGrantContext {
            server: "docs".into(),
            tool: "read".into(),
            schema_digest: "schema-a".into(),
            trust_digest: "trust-a".into(),
        };
        let good_mcp = mcp_tool_any_rule(&ctx);
        let (rules, dropped) = crate::permissions::migrate_exact_rules(vec![
            good_web.clone(),
            "web_fetch_scope:v1:not-a-url".into(),
            good_mcp.clone(),
            "mcp-tool:v1:not-hex".into(),
        ]);
        assert_eq!(rules, vec![good_web, good_mcp]);
        assert_eq!(dropped.len(), 2, "{dropped:?}");
    }

    #[test]
    fn pushes_have_no_durable_permission_rule() {
        assert!(grant_rule("bash", &json!({"command":"git push origin main"})).is_none());
        assert!(bash_exact_rule("git push origin main").is_none() || !bash_exact_rule("git push origin main").unwrap().starts_with("gitpush:"));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

        #[test]
        fn workspace_confinement_property(
            parts in proptest::collection::vec(
                proptest::prop_oneof![
                    4 => "[a-z0-9][a-z0-9_.-]{0,10}",
                    2 => proptest::strategy::Just("..".to_string()),
                    1 => proptest::strategy::Just(".".to_string()),
                    1 => proptest::strategy::Just(String::new()),
                    1 => proptest::strategy::Just("é-雪".to_string()),
                    1 => proptest::strategy::Just("name.".to_string()),
                    1 => proptest::strategy::Just("name ".to_string()),
                    1 => proptest::strategy::Just("a\\b".to_string()),
                ],
                0..8
            ),
            symlink_escape in proptest::bool::ANY,
            absolute in proptest::bool::ANY,
            repeated_slashes in proptest::bool::ANY
        ) {
            let dir = tempfile::tempdir().unwrap();
            let root = crate::winpath::canonicalize(dir.path()).unwrap();
            #[cfg(unix)]
            if symlink_escape {
                let outside = tempfile::tempdir().unwrap();
                std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
                prop_assert!(!inside(&root, "link/x"), "symlink escape must stay outside");
            }
            let separator = if repeated_slashes { "//" } else { "/" };
            let mut text = parts.join(separator);
            if absolute {
                text = format!("/{text}");
                prop_assert!(!inside(&root, &text), "absolute override must not be confined: {text:?}");
            }
            let got = inside(&root, &text);
            if let Some(full) = lexical(&root, &text) {
                // Independently reproduce lexical confinement: after cancelling
                // dotdot elements, the result may never have fewer components
                // than the workspace root nor sit on a different prefix.
                let expected = full.starts_with(&root);
                prop_assert_eq!(got, expected, "path {:?} resolved to {:?}", text, full);
            } else {
                prop_assert!(!got);
            }
            // No generated input may panic or turn a parent traversal into an inside path.
            if parts.iter().take_while(|p| *p == "..").count() > 0 {
                let parented = format!("../{}", text);
                prop_assert!(!inside(&root, &parented));
            }
        }

        #[test]
        fn exact_argv_matching_property(
            args in proptest::collection::vec(
                proptest::collection::vec(0usize..EXACT_TEST_CHARS.len(), 0..20)
                    .prop_map(|indexes| indexes.into_iter().map(|i| EXACT_TEST_CHARS[i]).collect::<String>()),
                0..7
            ),
            mutate_at in proptest::option::of(0usize..8)
        ) {
            let quote = |w: &str| format!("'{}'", w.replace('\'', "'\\''"));
            let mut words = vec!["echo".to_string()];
            words.extend(args.iter().cloned());
            let command = words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
            let cwd = std::env::current_dir().unwrap();
            let deliberately_refused = args
                .iter()
                .any(|w| w.contains(['\n', '\r', '\'', '\0']));
            if deliberately_refused {
                prop_assert!(bash_exact_rule_in(&command, &cwd).is_none(), "{command:?}");
                return Ok(());
            }
            let rule = bash_exact_rule_in(&command, &cwd)
                .unwrap_or_else(|| panic!("no exact rule for {command:?}"));
            prop_assert!(bash_exact_matches_in(&rule, &command, &cwd));
            if let Some(index) = mutate_at.filter(|i| *i < args.len()) {
                let mut changed = args.clone();
                changed[index].push('X');
                let mut changed_words = vec!["echo".to_string()];
                changed_words.extend(changed);
                let changed_command = changed_words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ");
                prop_assert!(!bash_exact_matches_in(&rule, &changed_command, &cwd));
            }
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
            Some("web_fetch_scope:v1:https://example.com/")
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
        let real = crate::winpath::canonicalize(data.path()).unwrap();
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

    #[test]
    fn execution_sink_table_covers_build_test_and_dev_entry_points() {
        for sink in [
            "conftest.py", "tests/conftest.py", "pytest.ini", "sub/pytest.ini",
            "build.rs", "crates/x/build.rs", "Cargo.toml", "crates/x/Cargo.toml", "Cargo.lock",
            "pyproject.toml", "setup.py", "setup.cfg", "tox.ini", "noxfile.py",
            ".yarnrc.yml", ".yarn/releases/yarn.js", "sub/.yarn/plugins/x.cjs", ".pnpmfile.cjs",
            ".devcontainer/devcontainer.json", "docker-compose.yml", "docker-compose.override.yml",
            "sub/docker-compose.test.yml", "Dockerfile", "docker/Dockerfile.dev",
            "lefthook.yml", ".husky/pre-commit", ".pre-commit-config.yaml",
            "Taskfile.yml", "sub/Taskfile.yml",
            "go.mod", "go.sum", "Gemfile", "Rakefile", ".mise.toml", ".tool-versions",
            "flake.nix", "shell.nix", "default.nix",
            "build.gradle", "build.gradle.kts", "sub/settings.gradle", "gradle.properties",
            "gradle/wrapper/gradle-wrapper.properties", "CMakeLists.txt", "cmake/Flags.cmake",
            "meson.build", "sub/meson_options.txt", "BUILD", "BUILD.bazel", "WORKSPACE",
            "WORKSPACE.bazel", "MODULE.bazel", ".bazelrc", "pom.xml", ".mvn/maven.config",
            "composer.json", "mise.toml",
        ] {
            assert!(
                elevated_write_sink(Path::new(sink)),
                "{sink} must be an execution sink"
            );
        }
        for plain in [
            "src/main.rs",
            "tests/test_conftest.py",
            "pyproject.toml.bak",
            "cargo.toml.txt",
            "compose.yml",
            "docker-compose.yml.bak",
            "go.mod.txt",
            "src/default.nix.txt",
            "src/ordinary.gradle.txt",
            "src/cmakeish.txt",
            "src/builder.rs",
            "src/pom.xml.bak",
        ] {
            assert!(
                !elevated_write_sink(Path::new(plain)),
                "{plain} must remain an ordinary path"
            );
        }
    }

    #[test]
    fn execution_sink_write_paths_are_recognized() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            ".git/hooks/pre-push",
            ".github/workflows/ci.yml",
            ".envrc",
            ".gitattributes",
            ".gitmodules",
            ".vscode/tasks.json",
            ".idea/workspace.xml",
            ".cargo/config.toml",
            "rust-toolchain.toml",
            ".nyq/instructions.md",
            "AGENTS.md",
            "package.json",
            "Makefile",
        ] {
            let args = serde_json::json!({"path": path});
            assert!(
                paths_under_sink("write_file", &args, dir.path())
                    || paths_under_git("write_file", &args, dir.path()),
                "{path}"
            );
        }
    }

    #[test]
    fn url_normalization_strips_path_capabilities_but_preserves_hierarchy() {
        let stripped = normalize_url(
            "https://example.com/owner/repo/Ab3dEf9012345678/more?x=1#frag",
        )
        .unwrap();
        assert!(!stripped.contains("Ab3dEf9012345678"), "{stripped}");
        assert!(stripped.starts_with("https://example.com/owner/repo"), "{stripped}");

        let known = normalize_url("https://example.com/owner/repo/github_pat_11AAAAAA").unwrap();
        assert!(!known.contains("github_pat_"), "{known}");
        let ordinary = normalize_url("https://example.com/docs/getting-started").unwrap();
        assert_eq!(ordinary, "https://example.com/docs/getting-started");
        // A username is userinfo, not a path capability; in particular SSH's
        // conventional `git` username is preserved rather than stripped as a secret.
        let sshish = normalize_url("https://git@example.com/owner/repo").unwrap();
        assert!(sshish.contains("git@"), "{sshish}");
    }

}
