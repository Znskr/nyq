//! Sandboxing for model-run shell commands.
//!
//! Linux re-executes nyq as `nyq __sandbox …`, which restricts its own
//! process and runs the shell as a child, so the whole command tree
//! inherits the policy and the helper can re-check `.git` links when the
//! child exits. The helper layers three mechanisms:
//! - a user+mount namespace that re-binds `.git/hooks`, `.git/config` and
//!   `.git/info` (for `attributes`) read-only over each writable root's `.git`,
//!   so commits and branches keep working while planted hooks and config
//!   redirects cannot run unsandboxed later. Self-bind mounts pin `.git`,
//!   the directories holding it, discovered worktree/submodule gitdirs and
//!   `core.hooksPath` targets, so `mv .git aside` fails with EBUSY instead
//!   of carrying the read-only mounts along. `.git` paths that are
//!   *symlinks* can never be mount points, so their identity (link text and
//!   resolved dev/ino) is recorded before the command and re-checked after
//!   it — also when it was killed: a swapped or deleted link is restored
//!   and the replacement quarantined for inspection;
//! - Landlock: reads everywhere, writes only to allowed roots, and TCP
//!   bind/connect denied on ABI v4+ when the network policy is off;
//! - a seccomp filter, also only when the network policy is off, that fails
//!   `socket()` with EACCES for AF_INET/AF_INET6 of any type (covering UDP)
//!   and for AF_UNIX — `NYQ_SANDBOX_UNIX=1` re-allows AF_UNIX — and fails
//!   `io_uring_setup`/`io_uring_enter`/`io_uring_register` with EPERM so
//!   IORING_OP_SOCKET cannot bypass the family check.
//!
//! macOS wraps the shell in `sandbox-exec` with an equivalent Seatbelt
//! profile, including deny rules for the same `.git` paths; the link-swap
//! check runs in the outer process after `sandbox-exec` exits. Other platforms
//! have no sandbox; `check` reports that. `NYQ_SANDBOX_GIT_WRITABLE=1` opts
//! out of git-metadata protection on both, `NYQ_SANDBOX_GIT_STRICT=1`
//! refuses to run when that protection cannot be applied (the default is a
//! warning and `partial` enforcement status).
#![cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// No sandbox: commands run with the user's full permissions.
    Off,
    /// Commands may read anything but write nothing (except temp dirs).
    ReadOnly,
    /// Commands may write only inside the workspace and temp dirs.
    #[default]
    WorkspaceWrite,
}

/// An environment flag counts as set when it is non-empty and not "0".
fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty() && v.to_str() != Some("0"))
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub mode: Mode,
    /// Allow network access from sandboxed commands.
    pub network: bool,
    /// Permit AF_UNIX sockets even when `network` is denied
    /// (`NYQ_SANDBOX_UNIX=1` sets the default). Only read by the Linux
    /// seccomp filter.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub unix_sockets: bool,
    /// Leave `.git/hooks`, `.git/config` and `.git/info` writable inside the
    /// sandbox, opting out of git-metadata protection
    /// (`NYQ_SANDBOX_GIT_WRITABLE=1` sets the default).
    pub git_writable: bool,
    /// Refuse to run the command when `.git` metadata protection cannot be
    /// applied, instead of warning and continuing
    /// (`NYQ_SANDBOX_GIT_STRICT=1` sets the default). Only read by the
    /// Linux helper.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub git_strict: bool,
    /// Let sandboxed commands read credential stores. Hidden by default;
    /// `NYQ_SANDBOX_ALLOW_CREDENTIALS=1` is the documented override.
    pub expose_credentials: bool,
    /// Strip git/forge credentials from the environment of every sandboxed
    /// command and pin git's credential prompts/helpers off. This is the
    /// structural push boundary: indirect pushes through scripts, build tools
    /// or aliases have no usable ambient credentials. Controlled only by the
    /// user-level `sandbox_push_credential_isolation` setting.
    pub push_credential_isolation: bool,
    /// Treat repository-local git config and helper files as credential
    /// stores too. The CI profile sets this because CI checkout actions often
    /// persist tokens in `.git/config`.
    pub hide_git_credentials: bool,
    /// Let sandboxed macOS commands use the pasteboard. This is controlled by
    /// the user-level `macos_allow_pasteboard` setting and defaults to false.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub macos_allow_pasteboard: bool,
    /// Whether network denial is known to be enforced. On macOS a failed or
    /// inconclusive runtime self-test clears only this bit, preserving the
    /// filesystem, credential, exec and .git parts of Seatbelt.
    pub network_enforcement: bool,
    /// Extra writable roots besides the workspace (WorkspaceWrite only).
    pub writable: Vec<PathBuf>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            network: false,
            unix_sockets: env_flag("NYQ_SANDBOX_UNIX"),
            git_writable: env_flag("NYQ_SANDBOX_GIT_WRITABLE"),
            git_strict: env_flag("NYQ_SANDBOX_GIT_STRICT"),
            expose_credentials: env_flag("NYQ_SANDBOX_ALLOW_CREDENTIALS"),
            push_credential_isolation: true,
            hide_git_credentials: false,
            macos_allow_pasteboard: false,
            network_enforcement: true,
            writable: Vec::new(),
        }
    }
}

/// Helper notes already shown to the model in this process.
static SHOWN_NOTES: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
    std::sync::Mutex::new(None);

/// The sandbox helper prints its notes (e.g. ".git metadata stays writable"
/// when a nested user namespace refuses the mounts) on every command. Keep
/// each distinct note the first time only; `SECURITY` warnings always stay.
pub fn first_notes_only(text: String) -> String {
    if !text.contains("nyq sandbox: ") {
        return text;
    }
    let mut shown = SHOWN_NOTES.lock().unwrap_or_else(|e| e.into_inner());
    let shown = shown.get_or_insert_with(Default::default);
    text.split_inclusive('\n')
        .filter(|line| {
            let l = line.trim_end();
            !l.starts_with("nyq sandbox: ") || l.contains("SECURITY") || shown.insert(l.to_string())
        })
        .collect()
}

/// First argument of the hidden re-exec helper: `nyq __sandbox ...`.
pub const HELPER_ARG: &str = "__sandbox";

/// Operator warning emitted when the macOS Seatbelt connect-denial probe fails.
pub const SEATBELT_NETWORK_DEGRADED_WARNING: &str = "SECURITY: the macOS Seatbelt network self-test did not prove connect denial; network-follows-trust is disabled for this session.";

fn temp_roots() -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    if cfg!(target_os = "macos") {
        v.extend(["/private/tmp", "/private/var/folders"].map(PathBuf::from));
    }
    v
}

/// Canonical `path` if it is a real directory under a system temp root and is
/// not `/` or an ancestor of `home`. Otherwise None.
fn accepted_tmpdir(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let canon = crate::winpath::canonicalize(path).ok()?;
    if !canon.is_dir() || canon == Path::new("/") {
        return None;
    }
    if let Some(home) = home {
        let home = crate::winpath::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if home.starts_with(&canon) {
            return None;
        }
    }
    let under = temp_roots().into_iter().any(|root| {
        let root = crate::winpath::canonicalize(&root).unwrap_or(root);
        canon.starts_with(&root)
    });
    under.then_some(canon)
}

fn warn_tmpdir(path: &Path) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ONCE: AtomicBool = AtomicBool::new(false);
    if ONCE.swap(true, Ordering::Relaxed) {
        return;
    }
    crate::ui::error(&format!(
        "ignoring TMPDIR ({}); it is not under a system temporary directory",
        path.display()
    ));
}

/// Paths every sandboxed command may write: temp dirs and harmless devices.
/// Terminal devices are deliberately absent: commands run in a new session
/// without a controlling terminal and must not be able to write back to the
/// user's tty.
fn scratch_paths() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = [
        "/tmp",
        "/var/tmp",
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/shm",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Some(t) = std::env::var_os("TMPDIR").filter(|t| !t.is_empty()) {
        let path = PathBuf::from(&t);
        match accepted_tmpdir(&path, dirs::home_dir().as_deref()) {
            Some(canon) => v.push(canon),
            None => warn_tmpdir(&path),
        }
    }
    if cfg!(target_os = "macos") {
        v.extend(["/private/tmp", "/private/var/folders"].map(PathBuf::from));
    }
    v
}

/// Writable roots for a command run in `cwd`.
fn writable_roots(policy: &Policy, cwd: &Path) -> Vec<PathBuf> {
    let mut v = scratch_paths();
    if policy.mode == Mode::WorkspaceWrite {
        v.push(cwd.to_path_buf());
        v.extend(policy.writable.iter().cloned());
    }
    v.retain(|p| p.exists());
    v
}

/// The account home from the passwd database, independent of the process's
/// current `$HOME` (which launchers can isolate).
#[cfg(unix)]
fn passwd_home() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStringExt;
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        let mut size = 4096usize;
        for _ in 0..8 {
            let mut buf = vec![0u8; size];
            let rc = libc::getpwuid_r(
                libc::geteuid(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            );
            if rc == libc::ERANGE {
                size *= 2;
                continue;
            }
            if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
                return None;
            }
            let bytes = CStr::from_ptr(pwd.pw_dir).to_bytes().to_vec();
            return (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_vec(bytes)));
        }
        None
    }
}

#[cfg(not(unix))]
fn passwd_home() -> Option<PathBuf> {
    None
}

fn effective_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

fn absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

/// The lexical path, its canonical target, and—for a not-yet-existing final
/// component—the canonical existing prefix with the missing suffix reattached.
fn canonical_variants(path: &Path) -> Vec<PathBuf> {
    let lexical = absolute(path.to_path_buf());
    let mut out = vec![lexical.clone()];
    let mut push = |p: PathBuf| {
        if !out.iter().any(|q| q == &p) {
            out.push(p);
        }
    };
    if let Ok(real) = crate::winpath::canonicalize(&lexical) {
        push(real);
        return out;
    }
    let mut missing = Vec::new();
    let mut cur = lexical.as_path();
    loop {
        match cur.parent() {
            Some(parent) if parent != cur => {
                missing.push(cur.file_name().map(|n| n.to_os_string()));
                cur = parent;
            }
            _ => break,
        }
        if let Ok(real) = crate::winpath::canonicalize(cur) {
            let mut resolved = real;
            for part in missing.iter().rev().flatten() {
                resolved.push(part);
            }
            push(resolved);
            break;
        }
    }
    out
}

fn push_credential(out: &mut Vec<PathBuf>, path: PathBuf) {
    for variant in canonical_variants(&path) {
        if !variant.as_os_str().is_empty()
            && variant != Path::new("/")
            && !out.iter().any(|q| q == &variant)
        {
            out.push(variant);
        }
    }
}

/// Credential paths for explicit homes and an environment lookup. Split out
/// from process state so tests can use a fake passwd home and fake overrides.
fn credential_paths_with(
    homes: &[PathBuf],
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut logical = Vec::new();
    let mut push = |p: PathBuf| {
        if !logical.iter().any(|q| q == &p) {
            logical.push(p);
        }
    };
    for home in homes {
        for rel in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".config/gcloud",
            ".kube",
            ".docker/config.json",
            ".netrc",
            ".git-credentials",
            ".config/git/credentials",
            ".config/ssh",
            ".local/share/ssh",
            ".config/glab-cli",
            ".config/tea",
            ".config/hub",
            ".1password/agent.sock",
            ".config/1password/agent.sock",
            ".codex",
        ] {
            push(home.join(rel));
        }
        for rel in [
            "Library/Keychains",
            "Library/Cookies",
            "Library/Application Support/GitHub CLI",
            "Library/Application Support/gcloud",
            "Library/Application Support/Docker",
            "Library/Group Containers/group.com.docker",
            "Library/Application Support/op",
            "Library/Application Support/1Password",
            "Library/Application Support/opencode",
            "Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock",
            "Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh",
            // Browser profile roots carry cookies, cookies databases, login
            // databases, keys and session state. Hiding the profile root is
            // broader than one credential file, but these roots are not a
            // normal development input and profile names are not fixed.
            "Library/Application Support/Google/Chrome",
            "Library/Application Support/Chromium",
            "Library/Application Support/Microsoft Edge",
            "Library/Application Support/BraveSoftware/Brave-Browser",
            "Library/Application Support/Firefox",
            // Safari's cookie store lives in the container, not Library/Cookies.
            "Library/Containers/com.apple.Safari",
        ] {
            push(home.join(rel));
        }
    }
    let env = |name: &str| getenv(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(p) = env("AWS_SHARED_CREDENTIALS_FILE") {
        push(p);
    }
    if let Some(p) = env("AWS_CONFIG_FILE") {
        push(p);
    }
    if let Some(paths) = getenv("KUBECONFIG").filter(|v| !v.is_empty()) {
        for p in std::env::split_paths(&paths) {
            if !p.as_os_str().is_empty() {
                push(p);
            }
        }
    }
    if let Some(p) = env("DOCKER_CONFIG") {
        push(p.join("config.json"));
    }
    if let Some(p) = env("GNUPGHOME") {
        push(p);
    }
    if let Some(p) = env("CLOUDSDK_CONFIG") {
        push(p);
    }
    let xdg = env("XDG_CONFIG_HOME");
    // Override-selected and default locations are both masked. A child can
    // mutate its own environment after launch, so selection must never make
    // the fallback store readable again.
    if let Some(p) = env("GH_CONFIG_DIR") {
        push(p);
    }
    if let Some(xdg) = &xdg {
        push(xdg.join("gh"));
        push(xdg.join("git/credentials"));
        push(xdg.join("glab-cli"));
        push(xdg.join("tea"));
        push(xdg.join("hub"));
    }
    for home in homes {
        push(home.join(".config/gh"));
        push(home.join(".config/git/credentials"));
        push(home.join(".config/glab-cli"));
        push(home.join(".config/tea"));
        push(home.join(".config/hub"));
    }
    if let Some(p) = env("GLAB_CONFIG_DIR") {
        push(p);
    }
    if let Some(p) = env("TEA_CONFIG_DIR") {
        push(p);
    }
    if let Some(p) = env("HUB_CONFIG") {
        push(p);
    }
    if let Some(p) = env("NETRC") {
        push(p);
    }
    if let Some(p) = env("GIT_CONFIG_GLOBAL") {
        push(p);
    }
    if let Some(p) = env("SSH_AUTH_SOCK") {
        push(p);
    }
    // Credential-broker sockets have stable runtime locations as well as
    // inherited spellings. Masking them is defense in depth; Linux also
    // applies a socket-family restriction below.
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        let runtime = env("XDG_RUNTIME_DIR").unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
        push(runtime.join("gnupg"));
        push(runtime.join("bus"));
        push(runtime.join("keyring"));
    }
    if let Some(address) = getenv("DBUS_SESSION_BUS_ADDRESS").and_then(|v| v.into_string().ok()) {
        for part in address.split(';') {
            if let Some(path) = part.strip_prefix("unix:path=") {
                push(PathBuf::from(path));
            }
        }
    }
    // nyq's profile holds provider credentials, sessions and settings. It is
    // `$NYQ_HOME` when overridden, otherwise ~/.nyq.
    push(crate::config::home());

    let mut out = Vec::new();
    for path in logical {
        push_credential(&mut out, path);
    }
    out
}

/// Credential stores a sandboxed command must not read. Linux cannot subtract
/// these from Landlock's `/` read rule, so the helper over-mounts them with
/// empty inaccessible files/directories inside its mount namespace; Seatbelt
/// denies reads directly. `NYQ_SANDBOX_ALLOW_CREDENTIALS=1` opts out.
fn credential_paths() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if let Some(home) = effective_home() {
        homes.push(home);
    }
    if let Some(home) = passwd_home() {
        if !homes.iter().any(|h| h == &home) {
            homes.push(home);
        }
    }
    credential_paths_with(&homes, &|name| std::env::var_os(name))
}

/// The real git directory behind a `.git` file (worktrees and submodules use
/// `gitdir: <path>`), resolved against the file's location.
fn resolve_gitfile(file: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let rel = text.trim().strip_prefix("gitdir:")?.trim();
    crate::winpath::canonicalize(file.parent()?.join(rel)).ok()
}

/// The directory shared by a repo's worktrees (holds `hooks` and `config`):
/// `gitdir/commondir` when the file exists, else `gitdir` itself.
fn common_gitdir(gitdir: &Path) -> PathBuf {
    std::fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .and_then(|s| crate::winpath::canonicalize(gitdir.join(s.trim())).ok())
        .unwrap_or_else(|| gitdir.to_path_buf())
}

/// What to create when a required `.git` path is missing, so it can be
/// bound read-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ensure {
    /// A single directory (e.g. `.git/hooks`).
    Dir,
    /// A directory chain (e.g. a `core.hooksPath` target).
    DirAll,
    /// An empty regular file (e.g. `.git/config`).
    File,
}

/// `.git` metadata a sandboxed command must not write or replace. Read-only
/// binds cover the contents; read-write self-binds pin the directories so
/// `rename`/`rmdir` fails with EBUSY — without them `mv .git .git-old`
/// carried the read-only mounts along and a fresh, writable `.git` took
/// their place. `cwd` and `writable` are the same roots the command may
/// write; paths are returned whether or not they exist.
#[derive(Clone, Debug, Default)]
pub struct GitTargets {
    /// Directories to self-bind over themselves (still writable): `.git`,
    /// the directories containing it, discovered gitdirs and their common
    /// dirs, `modules`/`worktrees` holders, `core.hooksPath` targets and
    /// every ancestor down to and including a writable root.
    pub pin: Vec<PathBuf>,
    /// Paths to create when missing, then bind read-only.
    pub required: Vec<(PathBuf, Ensure)>,
    /// Paths to bind read-only when they exist.
    pub readonly: Vec<PathBuf>,
    /// Repo-local config and credential/helper-shaped files. They are
    /// ordinarily readable (git needs some of them outside the CI threat
    /// model); CI mounts/denies them as unreadable instead.
    pub unreadable: Vec<PathBuf>,
    /// `.git` paths that are symlinks. A symlink can never be a mount
    /// point, so the link itself stays replaceable inside the sandbox;
    /// [`verify_links`] re-checks them after the command and reverts a
    /// swap. Recorded with their link text and resolved dev/ino.
    pub links: Vec<WatchedLink>,
    /// Coverage notes worth telling the user about (e.g. `.git` is a
    /// symlink, which stays replaceable but is watched and reverted).
    pub notes: Vec<String>,
}

/// Identity of a `.git`-related symlink recorded before a sandboxed
/// command runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchedLink {
    /// The symlink's own path (e.g. `<repo>/.git`, `<gitdir>/hooks`).
    pub path: PathBuf,
    /// What `read_link` returned at snapshot time.
    pub target: PathBuf,
    /// dev+ino the link resolved to at snapshot time; `None` when it did
    /// not resolve (a dangling link is still re-checked).
    pub ident: Option<(u64, u64)>,
}

/// Record `path` as a protected symlink — its link text plus the dev/ino
/// it resolves to — or `None` when it is not a symlink.
#[cfg(unix)]
fn watch_link(path: &Path) -> Option<WatchedLink> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_symlink() {
        return None;
    }
    let target = std::fs::read_link(path).ok()?;
    let ident = std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    Some(WatchedLink {
        path: path.to_path_buf(),
        target,
        ident,
    })
}

/// Windows has no sandboxed commands; the link list stays empty.
#[cfg(not(unix))]
fn watch_link(_path: &Path) -> Option<WatchedLink> {
    None
}

/// Move `path` aside to a `<name>.nyq-quarantine-<ts>` sibling so a planted
/// replacement survives for inspection but cannot run.
#[cfg(unix)]
fn quarantine(path: &Path) -> Result<PathBuf, String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".into());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    for i in 0..100u32 {
        let suffix = if i == 0 {
            format!("nyq-quarantine-{ts}")
        } else {
            format!("nyq-quarantine-{ts}-{i}")
        };
        let cand = parent.join(format!("{name}.{suffix}"));
        if std::fs::symlink_metadata(&cand).is_err() {
            return match std::fs::rename(path, &cand) {
                Ok(()) => Ok(cand),
                Err(e) => Err(format!("rename to {}: {e}", cand.display())),
            };
        }
    }
    Err(format!("no free quarantine name beside {}", path.display()))
}

/// Recreate a watched link with its recorded target.
#[cfg(unix)]
fn relink(w: &WatchedLink) -> Result<(), String> {
    std::os::unix::fs::symlink(&w.target, &w.path).map_err(|e| e.to_string())
}

/// Re-check one watched `.git` link after a sandboxed command. `None` when
/// it is untouched; otherwise the swap is reverted — the impostor moved to
/// a quarantine name and the original link restored — and a loud warning
/// is returned for the tool output.
#[cfg(unix)]
fn verify_link(w: &WatchedLink) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let path = w.path.display();
    let md = match std::fs::symlink_metadata(&w.path) {
        Ok(md) => md,
        Err(_) => {
            return Some(match relink(w) {
                Ok(()) => format!(
                    "SECURITY: {path} is a protected .git symlink that was deleted inside the \
                     sandbox; the original link was restored"
                ),
                Err(e) => format!(
                    "SECURITY: {path} is a protected .git symlink that was deleted inside the \
                     sandbox; restoring it failed: {e}"
                ),
            });
        }
    };
    if !md.file_type().is_symlink() {
        // A real file/dir sits where the link was — the classic swap.
        let kind = if md.is_dir() { "directory" } else { "file" };
        return Some(
            match quarantine(&w.path).and_then(|q| relink(w).map(|_| q)) {
                Ok(q) => format!(
                    "SECURITY: {path} is a protected .git symlink that was replaced by a real \
                 {kind} inside the sandbox; it was quarantined to {} and the original link \
                 restored — inspect it before deleting",
                    q.display()
                ),
                Err(e) => format!(
                    "SECURITY: {path} is a protected .git symlink that was replaced by a real \
                 {kind} inside the sandbox; quarantining it and restoring the link failed: {e}"
                ),
            },
        );
    }
    if std::fs::read_link(&w.path).ok().as_deref() != Some(w.target.as_path()) {
        // The link itself was retargeted: quarantine the impostor link.
        let new = std::fs::read_link(&w.path)
            .map(|t| t.display().to_string())
            .unwrap_or_default();
        return Some(
            match quarantine(&w.path).and_then(|q| relink(w).map(|_| q)) {
                Ok(q) => format!(
                    "SECURITY: {path} is a protected .git symlink that was retargeted to {new} \
                 inside the sandbox; the new link was quarantined to {} and the original \
                 restored",
                    q.display()
                ),
                Err(e) => format!(
                    "SECURITY: {path} is a protected .git symlink that was retargeted to {new} \
                 inside the sandbox; quarantining it and restoring the link failed: {e}"
                ),
            },
        );
    }
    // Same link text; make sure it still resolves to the same object —
    // `mv realgit aside; mkdir realgit` keeps the link but plants a new
    // gitdir behind it. Quarantine the impostor at the resolved path; the
    // original inode was moved aside by the command and cannot be found.
    let ident = std::fs::metadata(&w.path).ok().map(|m| (m.dev(), m.ino()));
    if ident != w.ident {
        let moved = crate::winpath::canonicalize(&w.path)
            .ok()
            .map(|real| match quarantine(&real) {
                Ok(q) => format!(
                    "; the impostor at {} was quarantined to {}",
                    real.display(),
                    q.display()
                ),
                Err(e) => format!(
                    "; quarantining the impostor at {} failed: {e}",
                    real.display()
                ),
            })
            .unwrap_or_else(|| "; the impostor could not be located".into());
        return Some(format!(
            "SECURITY: the target of {path} (a protected .git symlink) was replaced inside the \
             sandbox{moved}. The original {} was moved aside by the command; look for a renamed \
             copy and check the repository before trusting it",
            w.target.display()
        ));
    }
    None
}

/// Re-check every watched `.git` link after a sandboxed command and return
/// one warning per tampered link (empty when nothing was swapped).
#[cfg(unix)]
fn verify_links(watched: &[WatchedLink]) -> Vec<String> {
    watched.iter().filter_map(verify_link).collect()
}

/// Windows has no sandboxed commands; nothing to re-check.
#[cfg(not(unix))]
fn verify_links(_watched: &[WatchedLink]) -> Vec<String> {
    Vec::new()
}

/// Watches `.git` symlinks across a sandboxed command: `watch` records
/// them before spawn and `finish` re-checks them afterwards — a swapped or
/// deleted link is restored and the replacement quarantined for
/// inspection. `Drop` runs the check too, so timeout, kill and
/// early-return paths are covered as well.
#[derive(Debug)]
pub struct GitLinkGuard {
    watched: Vec<WatchedLink>,
    done: bool,
}

impl GitLinkGuard {
    /// Snapshot the `.git` links a command in `cwd` could swap. Empty when
    /// commands run unsandboxed or `.git` stays writable by policy.
    pub fn watch(policy: &Policy, cwd: &Path) -> Self {
        let watched = if policy.mode == Mode::Off || policy.git_writable {
            Vec::new()
        } else {
            git_targets(cwd, &writable_roots(policy, cwd)).links
        };
        Self {
            watched,
            done: false,
        }
    }

    /// Verify every watched link, quarantining replacements and restoring
    /// originals; returns one warning per tampered link. Idempotent —
    /// `Drop` runs whatever is left.
    pub fn finish(&mut self) -> Vec<String> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        verify_links(&self.watched)
    }
}

impl Drop for GitLinkGuard {
    fn drop(&mut self) {
        for warning in self.finish() {
            crate::ui::error(&warning);
        }
    }
}

/// Collapse `.` and `..` lexically without touching the filesystem.
fn normalize_path(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Unescape and un-comment a git config value.
fn unquote_git(v: &str) -> String {
    let mut s = String::new();
    let mut quoted = false;
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => match chars.next() {
                Some('n') => s.push('\n'),
                Some('t') => s.push('\t'),
                Some(other) => s.push(other),
                None => {}
            },
            '#' | ';' if !quoted => break,
            c => s.push(c),
        }
    }
    s.trim_end().to_string()
}

/// Resolve an `[include] path` value: `~/` to home, relative to the
/// directory of the config file that contains it.
fn expand_config_path(v: &str, dir: Option<&Path>) -> PathBuf {
    if let Some(rest) = v.strip_prefix("~/") {
        if let Some(h) = dirs::home_dir() {
            return h.join(rest);
        }
    }
    let p = PathBuf::from(v);
    if p.is_absolute() {
        p
    } else {
        dir.map(|d| d.join(&p)).unwrap_or(p)
    }
}

/// All values for `key` in `section` of a git config file, following
/// unconditional `[include] path=` chains up to four levels deep (parsing
/// the file directly, so no git command or hook runs). Section matches
/// `name` or `name.sub`, keys and names case-insensitively.
fn git_config_values(path: &Path, section: &str, key: &str, depth: u8) -> Vec<String> {
    if depth > 4 {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut current = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            current = match rest.split_once('"') {
                // [name "sub"] → name.sub
                Some((name, sub)) => format!(
                    "{}.{}",
                    name.trim().to_lowercase(),
                    sub.split('"').next().unwrap_or(sub).trim().to_lowercase()
                ),
                None => rest.split(']').next().unwrap_or("").trim().to_lowercase(),
            };
            continue;
        }
        let (k, v) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), unquote_git(v.trim())),
            None => (line.trim(), "true".to_string()), // a bare key means true
        };
        if current == section && k.eq_ignore_ascii_case(key) {
            out.push(v.clone());
        }
        if current == "include" && k.eq_ignore_ascii_case("path") && !v.is_empty() {
            let inc = expand_config_path(&v, path.parent());
            out.extend(git_config_values(&inc, section, key, depth + 1));
        }
    }
    out
}

/// Last value wins across `files` (worktree config outranks common config).
fn git_config_last(files: &[PathBuf], section: &str, key: &str) -> Option<String> {
    files
        .iter()
        .flat_map(|f| git_config_values(f, section, key, 0))
        .last()
}

/// Whether a boolean config key (e.g. `extensions.worktreeConfig`) is set.
fn git_config_truthy(path: &Path, section: &str, key: &str) -> bool {
    git_config_values(path, section, key, 0)
        .last()
        .is_some_and(|v| matches!(v.to_lowercase().as_str(), "true" | "yes" | "on" | "1"))
}

/// The worktree top-level behind a linked-worktree gitdir: the `<gitdir>/gitdir`
/// back-pointer holds the worktree's `.git` file path.
fn worktree_root(gitdir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(gitdir.join("gitdir")).ok()?;
    let n = normalize_path(&PathBuf::from(text.trim()));
    n.parent().map(Path::to_path_buf)
}

/// A submodule's worktree directory from `core.worktree` in its config,
/// resolved relative to the gitdir.
fn module_root(gitdir: &Path) -> Option<PathBuf> {
    let w = git_config_last(&[gitdir.join("config")], "core", "worktree")?;
    let p = PathBuf::from(w);
    Some(normalize_path(&if p.is_absolute() {
        p
    } else {
        gitdir.join(p)
    }))
}

/// The `core.hooksPath` directory for `gitdir`, if configured. Relative
/// paths resolve against the worktree top-level (where hooks run).
fn hooks_path(gitdir: &Path, common: &Path, root: Option<&Path>) -> Option<PathBuf> {
    let files = vec![
        common.join("config"),
        gitdir.join("config"),
        gitdir.join("config.worktree"),
    ];
    let v = git_config_last(&files, "core", "hookspath")?;
    if v.trim().is_empty() {
        return None;
    }
    let p = PathBuf::from(v);
    let resolved = if p.is_absolute() {
        normalize_path(&p)
    } else {
        let root = root
            .map(Path::to_path_buf)
            .or_else(|| worktree_root(gitdir))
            .or_else(|| module_root(gitdir))?;
        normalize_path(&root.join(p))
    };
    // A hooks path that is the whole worktree cannot be carved out without
    // making the workspace read-only; that is not a real configuration.
    if root.is_some_and(|r| resolved == normalize_path(r)) {
        return None;
    }
    Some(resolved)
}

/// `dir` plus every ancestor that still sits under a writable root becomes
/// a mount point, so none of them can be moved aside. `dir` itself is
/// pinned even outside the roots (a gitdir need not be writable).
fn push_pin(
    out: &mut GitTargets,
    seen: &mut std::collections::HashSet<PathBuf>,
    dir: &Path,
    under: &dyn Fn(&Path) -> bool,
) {
    let mut d = Some(dir.to_path_buf());
    while let Some(p) = d {
        let inside = under(&p);
        if inside || p == *dir {
            if let Ok(c) = crate::winpath::canonicalize(&p) {
                if seen.insert(c.clone()) {
                    out.pin.push(c);
                }
            }
        }
        if !inside {
            break;
        }
        d = p.parent().map(Path::to_path_buf);
    }
}


/// Whether a top-level git-metadata name is credential-bearing configuration
/// or shaped like a credential helper/store. This is deliberately broader
/// than the exact filenames used by one CI provider: repository-local helper
/// arrangements are convention-dependent, and in the CI profile availability
/// of these files matters far less than confidentiality.
fn credential_shaped_git_name(name: &std::ffi::OsStr) -> bool {
    let Some(lower) = name.to_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    lower == "config"
        || lower == "config.worktree"
        || lower.contains("credential")
        || lower.contains("helper")
}

fn push_unreadable_git_path(out: &mut GitTargets, path: &Path) {
    for variant in canonical_variants(path) {
        if !out.unreadable.contains(&variant) {
            out.unreadable.push(variant);
        }
    }
}

/// Config files plus credential/helper-shaped files directly inside a git
/// metadata directory. The scan is intentionally shallow: `.git/objects` can
/// be huge, and helper scripts/stores used by CI checkout actions are
/// top-level metadata files rather than object database content.
fn add_unreadable_git_paths(out: &mut GitTargets, gitdir: &Path, common: &Path) {
    for base in [gitdir, common] {
        for name in ["config", "config.worktree"] {
            push_unreadable_git_path(out, &base.join(name));
        }
        if let Ok(entries) = std::fs::read_dir(base) {
            for entry in entries.flatten() {
                if credential_shaped_git_name(&entry.file_name()) {
                    push_unreadable_git_path(out, &entry.path());
                }
            }
        }
    }
}

/// Every `.git` path the sandbox pins or makes read-only: hooks, config and
/// metadata under every reachable git dir, so a planted hook or
/// `core.hooksPath` redirect cannot run later outside the sandbox — and
/// directories that must not be moved aside to hide the protection.
/// Submodule (`modules/*`) and linked-worktree (`worktrees/*`) gitdirs are
/// covered wherever they sit.
fn git_targets(cwd: &Path, writable: &[PathBuf]) -> GitTargets {
    let under = |p: &Path| writable.iter().any(|root| p.starts_with(root));
    let mut out = GitTargets::default();
    let mut pin_seen = std::collections::HashSet::new();
    // Queue of (gitdir, worktree top-level) pairs to expand.
    let mut work: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();

    let consider = |dir: &Path,
                    out: &mut GitTargets,
                    pin_seen: &mut std::collections::HashSet<PathBuf>,
                    work: &mut Vec<(PathBuf, Option<PathBuf>)>| {
        if !under(dir) {
            return;
        }
        let git = dir.join(".git");
        match std::fs::metadata(&git) {
            Ok(m) if m.is_dir() => {
                // `.git` a directory — or a symlink to one. A symlink cannot
                // be a mount point, so the link itself stays replaceable
                // (`mv .git aside` works); it is recorded for the
                // post-command check and the resolved gitdir still gets
                // pinned and read-only below.
                push_pin(out, pin_seen, dir, &under);
                if let Ok(gd) = crate::winpath::canonicalize(&git) {
                    if let Some(l) = watch_link(&git) {
                        out.notes.push(format!(
                            "{} is a symlink; it stays replaceable inside the sandbox, but a \
                             swap is detected and reverted after the command",
                            git.display()
                        ));
                        out.links.push(l);
                    }
                    push_pin(out, pin_seen, &gd, &under);
                    work.push((gd, Some(dir.to_path_buf())));
                }
            }
            Ok(_) => {
                // A `gitdir:` pointer file (worktree, submodule): the file
                // gets a read-only bind, which also pins it against rename.
                // A *symlinked* pointer file is still replaceable, so it is
                // recorded for the post-command check.
                if let Some(gd) = resolve_gitfile(&git) {
                    out.links.extend(watch_link(&git));
                    out.readonly.push(git);
                    push_pin(out, pin_seen, dir, &under);
                    work.push((gd, Some(dir.to_path_buf())));
                }
            }
            Err(_) => {
                // A dangling `.git` symlink resolves to nothing yet, but the
                // link can still be swapped aside and replaced — record it.
                if let Some(l) = watch_link(&git) {
                    out.notes.push(format!(
                        "{} is a symlink; it stays replaceable inside the sandbox, but a \
                         swap is detected and reverted after the command",
                        git.display()
                    ));
                    out.links.push(l);
                }
            }
        }
    };
    for root in writable {
        consider(root, &mut out, &mut pin_seen, &mut work);
    }
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        consider(d, &mut out, &mut pin_seen, &mut work);
        dir = d.parent();
    }

    let mut seen = std::collections::HashSet::new();
    let mut common_seen = std::collections::HashSet::new();
    while let Some((gitdir, root)) = work.pop() {
        if !seen.insert(gitdir.clone()) {
            continue;
        }
        let common = common_gitdir(&gitdir);
        push_pin(&mut out, &mut pin_seen, &gitdir, &under);
        push_pin(&mut out, &mut pin_seen, &common, &under);
        if common_seen.insert(common.clone()) {
            out.required.extend([
                (common.join("config"), Ensure::File),
                (common.join("hooks"), Ensure::Dir),
                // `info` holds `attributes` and `exclude`, which steer later
                // git runs the same way hooks do. Git creates it lazily, so
                // it may be missing — require it so the whole directory is
                // read-only even when it does not exist yet.
                (common.join("info"), Ensure::Dir),
            ]);
            // `hooks` may be a symlink whose target lives in a writable
            // root; the bind lands on the target through the link, but list
            // the real path too (it is what seatbelt matches). The link
            // itself cannot be pinned — a symlink is never a mount point —
            // so it is recorded for the post-command check, as are the
            // config/info links.
            let hooks = common.join("hooks");
            if let Some(l) = watch_link(&hooks) {
                out.notes.push(format!(
                    "{} is a symlink; it stays replaceable inside the sandbox, but a \
                     swap is detected and reverted after the command",
                    hooks.display()
                ));
                out.links.push(l);
            }
            for p in [common.join("config"), common.join("info")] {
                out.links.extend(watch_link(&p));
            }
            if let Ok(real) = crate::winpath::canonicalize(&hooks) {
                if real != hooks && under(&real) {
                    out.readonly.push(real.clone());
                    push_pin(&mut out, &mut pin_seen, &real, &under);
                }
            }
        }
        // Per-gitdir files that steer where shared metadata lives.
        for f in ["commondir", "gitdir", "config.worktree"] {
            let p = gitdir.join(f);
            if p.exists() {
                out.readonly.push(p.clone());
            }
            out.links.extend(watch_link(&p));
        }
        if git_config_truthy(&common.join("config"), "extensions", "worktreeconfig") {
            out.required
                .push((gitdir.join("config.worktree"), Ensure::File));
        }
        add_unreadable_git_paths(&mut out, &gitdir, &common);
        // Where hooks actually run when core.hooksPath is set.
        if let Some(hp) = hooks_path(&gitdir, &common, root.as_deref()) {
            if under(&hp) {
                out.links.extend(watch_link(&hp));
                out.required.push((hp.clone(), Ensure::DirAll));
                push_pin(&mut out, &mut pin_seen, &hp, &under);
            }
        }
        // Submodule and linked-worktree gitdirs under the common dir; the
        // holders get pinned so `mv .git/modules aside` fails too.
        for nest in ["modules", "worktrees"] {
            let holder = common.join(nest);
            if holder.is_dir() {
                push_pin(&mut out, &mut pin_seen, &holder, &under);
                if let Ok(entries) = std::fs::read_dir(&holder) {
                    for e in entries.flatten() {
                        if e.file_type().is_ok_and(|t| t.is_dir()) {
                            if let Ok(sub) = crate::winpath::canonicalize(e.path()) {
                                work.push((sub, None));
                            }
                        }
                    }
                }
            }
        }
    }
    // The same path can arrive from several discoveries.
    let mut ro_seen = std::collections::HashSet::new();
    out.readonly.retain(|p| ro_seen.insert(p.clone()));
    let mut req_seen = std::collections::HashSet::new();
    out.required.retain(|(p, _)| req_seen.insert(p.clone()));
    let mut unreadable_seen = std::collections::HashSet::new();
    out.unreadable.retain(|p| unreadable_seen.insert(p.clone()));
    let mut link_seen = std::collections::HashSet::new();
    out.links.retain(|l| link_seen.insert(l.path.clone()));
    out.notes.dedup();
    out
}

#[cfg(not(windows))]
fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Resolve Git Bash without selecting the WSL launcher under Windows.
#[cfg(any(windows, test))]
fn windows_bash(
    paths: impl Iterator<Item = PathBuf>,
    system_root: Option<&Path>,
) -> Option<PathBuf> {
    // Empty or relative PATH entries resolve against the workspace; never run a planted bash.exe.
    paths
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| crate::winpath::canonicalize(dir.join("bash.exe")).ok())
        .find(|p| {
            let under_system = system_root.is_some_and(|root| {
                let root =
                    crate::winpath::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                p.to_string_lossy().to_lowercase().starts_with(&format!(
                    "{}{}",
                    root.to_string_lossy().to_lowercase(),
                    std::path::MAIN_SEPARATOR
                ))
            });
            p.is_file() && !under_system
        })
}

fn shell_argv(script: &str, windows: bool, bash_exe: Option<&Path>, bash: bool) -> Vec<String> {
    if windows {
        return match bash_exe {
            Some(path) => vec![
                path.to_string_lossy().into_owned(),
                "-c".into(),
                script.into(),
            ],
            None => vec!["cmd".into(), "/S".into(), "/C".into(), script.into()],
        };
    }
    vec![
        if bash { "bash" } else { "sh" }.into(),
        "-c".into(),
        script.into(),
    ]
}

/// Whether shell commands use the Windows `cmd /S /C` fallback rather than a
/// POSIX-compatible bash. Exact argv cannot be preserved through that
/// interpreter with nyq's POSIX lexer.
pub(crate) fn shell_is_cmd_fallback() -> bool {
    #[cfg(windows)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        return windows_bash(std::env::split_paths(&path), Some(&root)).is_none();
    }
    #[cfg(not(windows))]
    false
}

fn shell(script: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let bash = windows_bash(std::env::split_paths(&path), Some(&root));
        shell_argv(script, true, bash.as_deref(), false)
    }
    #[cfg(not(windows))]
    shell_argv(script, false, None, find_in_path("bash").is_some())
}

/// Environment variables that can carry or select push credentials. `GIT_CONFIG*`
/// is a prefix because `GIT_CONFIG_PARAMETERS` and numbered key/value pairs can
/// re-enable credential helpers; `BITBUCKET_*` follows the same forge-token shape.
fn push_credential_env_key(key: &std::ffi::OsStr) -> bool {
    let key = key.to_string_lossy();
    let upper = key.to_ascii_uppercase();
    key.starts_with("GIT_CONFIG")
        || key.starts_with("GIT_CREDENTIAL")
        || key.starts_with("BITBUCKET_")
        || upper.contains("TOKEN")
        || upper.contains("_PAT")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("API_KEY")
        || upper.contains("ACCESS_KEY")
        || upper.contains("CREDENTIAL")
        || matches!(
            key.as_ref(),
            "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "GIT_SSH"
                | "GIT_SSH_COMMAND"
                | "GIT_ASKPASS"
                | "SSH_ASKPASS"
                | "GIT_TERMINAL_PROMPT"
        )
}

/// The environment removal/set pairs enforcing the credential-isolation
/// boundary. Values never contain credentials; they only close ambient
/// authentication paths for the child command.
pub(crate) fn push_credential_environment<I>(
    vars: I,
) -> (Vec<std::ffi::OsString>, Vec<(&'static str, String)>)
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    push_credential_environment_with_passthrough(vars, &crate::settings::current().sandbox_env_passthrough)
}

pub(crate) fn push_credential_environment_with_passthrough<I>(
    vars: I,
    passthrough: &[String],
) -> (Vec<std::ffi::OsString>, Vec<(&'static str, String)>)
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let pass = |key: &std::ffi::OsStr| {
        key.to_str().is_some_and(|name| {
            passthrough.iter().any(|allowed| {
                #[cfg(windows)]
                { allowed.eq_ignore_ascii_case(name) }
                #[cfg(not(windows))]
                { allowed == name }
            })
        })
    };
    let mut remove: Vec<_> = vars
        .into_iter()
        .filter_map(|(key, _)| (push_credential_env_key(&key) && !pass(&key)).then_some(key))
        .collect();
    for key in [
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_TERMINAL_PROMPT",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
        "GITLAB_TOKEN",
        "GL_TOKEN",
        "CI_JOB_TOKEN",
    ] {
        let key = std::ffi::OsString::from(key);
        if !remove.iter().any(|k| k == &key) {
            remove.push(key);
        }
    }
    let null = crate::git_repo::null_device();
    let set = vec![
        ("GIT_CONFIG_COUNT", "3".to_string()),
        ("GIT_CONFIG_KEY_0", "credential.helper".to_string()),
        ("GIT_CONFIG_VALUE_0", String::new()),
        ("GIT_CONFIG_KEY_1", "core.sshCommand".to_string()),
        ("GIT_CONFIG_VALUE_1", "false".to_string()),
        ("GIT_CONFIG_KEY_2", "core.askpass".to_string()),
        (
            "GIT_CONFIG_VALUE_2",
            if cfg!(windows) {
                "false".into()
            } else {
                "/bin/false".into()
            },
        ),
        ("GIT_CONFIG_GLOBAL", null.to_string()),
        ("GIT_CONFIG_SYSTEM", null.to_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
        ("GIT_TERMINAL_PROMPT", "0".to_string()),
        (
            "GIT_ASKPASS",
            if cfg!(windows) {
                "false".into()
            } else {
                "/bin/false".into()
            },
        ),
        (
            "SSH_ASKPASS",
            if cfg!(windows) {
                "false".into()
            } else {
                "/bin/false".into()
            },
        ),
        ("GIT_SSH_COMMAND", "false".to_string()),
        ("GIT_SSH", "false".to_string()),
    ];
    (remove, set)
}

/// Apply the structural push-credential boundary to a child command. It is
/// deliberately applied after the CI env scrub: even an explicitly passed
/// through forge token must not turn an indirect script push into an
/// authenticated one.
fn apply_push_credential_isolation(command: &mut tokio::process::Command) {
    let (remove, set) = push_credential_environment(std::env::vars_os());
    for key in remove {
        command.env_remove(key);
    }
    for (key, value) in set {
        command.env(key, value);
    }
}

fn confinement_active(policy: &Policy) -> bool {
    policy.mode != Mode::Off && policy.push_credential_isolation
}


/// Result of the macOS runtime network-denial probe. Only an EPERM/EACCES
/// connect error is proof of denial; every other outcome is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatbeltNetworkSelftest {
    Denied,
    Connected,
    Unknown,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn classify_seatbelt_probe(output: &std::process::Output) -> SeatbeltNetworkSelftest {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if text.split_whitespace().any(|token| token == "NYQ_PROBE_CONNECTED") {
        return SeatbeltNetworkSelftest::Connected;
    }
    // Python exposes EPERM as 1 and EACCES as 13. Parse the probe's integer
    // token exactly: 10, 130 and similar errnos merely starting with those
    // digits are not proof of Seatbelt denial.
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for pair in tokens.windows(2) {
        if pair[0] == "NYQ_PROBE_ERRNO" && matches!(pair[1].parse::<i32>(), Ok(1 | 13)) {
            return SeatbeltNetworkSelftest::Denied;
        }
    }
    SeatbeltNetworkSelftest::Unknown
}

/// Runtime probe that Seatbelt really denies a network connect when network
/// is off. Only macOS needs the probe: Linux network denial is exercised by
/// the integration suite.
#[cfg(target_os = "macos")]
pub async fn seatbelt_network_selftest(
    policy: &Policy,
    cwd: &Path,
) -> Result<SeatbeltNetworkSelftest, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("could not open the self-test listener: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("could not read the self-test listener address: {e}"))?
        .port();
    let mut probe_policy = policy.clone();
    probe_policy.network = false;
    if probe_policy.mode == Mode::Off {
        return Ok(SeatbeltNetworkSelftest::Unknown);
    }
    let py = format!(
        "import socket\ns=socket.socket()\ns.settimeout(2)\ntry:\n s.connect(('127.0.0.1',{port}))\n print('NYQ_PROBE_CONNECTED')\nexcept OSError as e:\n print('NYQ_PROBE_ERRNO', e.errno)"
    );
    let probe = format!(
        "/usr/bin/python3 -c {}",
        crate::task::shell_quote(&py)
    );
    let mut command = shell_command(&probe_policy, cwd, &probe).map_err(|e| e.to_string())?;
    let output = match tokio::time::timeout(std::time::Duration::from_secs(5), command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Err(format!("could not run the Seatbelt self-test: {e}")),
        Err(_) => return Ok(SeatbeltNetworkSelftest::Unknown),
    };
    drop(listener);
    Ok(classify_seatbelt_probe(&output))
}

/// Cached process-wide self-test result. Startup performs the probe before
/// hooks, MCP servers, extensions or tools can rely on network isolation;
/// dispatch reuses this result instead of rerunning a network probe at the
/// trust-boundary warning.
#[cfg(target_os = "macos")]
pub async fn seatbelt_network_selftest_cached(
    policy: &Policy,
    cwd: &Path,
) -> Result<SeatbeltNetworkSelftest, String> {
    static CACHE: std::sync::OnceLock<
        tokio::sync::Mutex<Option<Result<SeatbeltNetworkSelftest, String>>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    if let Some(result) = cache.lock().await.as_ref() {
        return result.clone();
    }
    let result = seatbelt_network_selftest(policy, cwd).await;
    *cache.lock().await = Some(result.clone());
    result
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
pub async fn seatbelt_network_selftest_cached(
    _policy: &Policy,
    _cwd: &Path,
) -> Result<SeatbeltNetworkSelftest, String> {
    Ok(SeatbeltNetworkSelftest::Unknown)
}

/// Apply a cached runtime self-test to a policy before the policy is shared
/// with hooks or tools. Anything other than proof of denial disables only the
/// network-enforcement bit; the rest of the sandbox remains intact.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn apply_seatbelt_network_selftest(
    policy: &mut Policy,
    result: &Result<SeatbeltNetworkSelftest, String>,
) -> bool {
    if matches!(result, Ok(SeatbeltNetworkSelftest::Denied)) || !policy.network_enforcement {
        return false;
    }
    policy.network_enforcement = false;
    true
}

/// A shell command running `script` in `cwd`, confined according to the policy.
pub fn shell_command(
    policy: &Policy,
    cwd: &Path,
    script: &str,
) -> anyhow::Result<tokio::process::Command> {
    shell_command_with_containment(policy, cwd, script, None)
}

/// [`shell_command`], with an optional Linux cgroup the helper joins before
/// any user-controlled code can run. The cgroup is the revocation unit for
/// network-enabled commands; filesystem sandboxing then prevents the command
/// from writing itself back out through cgroupfs.
pub(crate) fn shell_command_with_containment(
    policy: &Policy,
    cwd: &Path,
    script: &str,
    containment: Option<&Path>,
) -> anyhow::Result<tokio::process::Command> {
    // CI's repo-credential boundary is part of the profile, not an opt-in a
    // caller may accidentally drop while constructing a policy by hand.
    let effective;
    let policy = if (crate::profiles::is_ci() || policy.push_credential_isolation)
        && !policy.hide_git_credentials
    {
        effective = Policy {
            hide_git_credentials: true,
            ..policy.clone()
        };
        &effective
    } else {
        policy
    };
    let argv = shell(script);
    let argv = match policy.mode {
        Mode::Off => argv,
        _ => wrap(policy, cwd, argv, containment)?,
    };
    #[cfg(target_os = "macos")]
    if !policy.network && !policy.network_enforcement && crate::profiles::is_ci() {
        anyhow::bail!(
            "macOS Seatbelt network enforcement is unavailable; CI fails closed rather than running a network-isolated command unenforced"
        );
    }
    let mut c = shell_process(&argv);
    c.current_dir(cwd);
    if crate::envscrub::enabled() {
        // The helper process and the shell it spawns both inherit this set.
        crate::envscrub::apply(&mut c, &crate::envscrub::passthrough());
    }
    if confinement_active(policy) {
        apply_push_credential_isolation(&mut c);
    }
    Ok(c)
}

/// A direct argv command running in `cwd`, confined according to the policy.
/// Unlike [`shell_command`], argv[0] is the executable actually spawned; no
/// shell PATH lookup or shell re-parsing takes place.
pub(crate) fn direct_command(
    policy: &Policy,
    cwd: &Path,
    argv: &[String],
    containment: Option<&Path>,
) -> anyhow::Result<tokio::process::Command> {
    if argv.is_empty() || argv[0].is_empty() {
        anyhow::bail!("direct execution needs a non-empty argv");
    }
    let effective;
    let policy = if (crate::profiles::is_ci() || policy.push_credential_isolation)
        && !policy.hide_git_credentials
    {
        effective = Policy {
            hide_git_credentials: true,
            ..policy.clone()
        };
        &effective
    } else {
        policy
    };
    let argv = match policy.mode {
        Mode::Off => argv.to_vec(),
        _ => wrap(policy, cwd, argv.to_vec(), containment)?,
    };
    let mut c = shell_process(&argv);
    c.current_dir(cwd);
    if crate::envscrub::enabled() {
        crate::envscrub::apply(&mut c, &crate::envscrub::passthrough());
    }
    if confinement_active(policy) {
        apply_push_credential_isolation(&mut c);
    }
    Ok(c)
}

fn shell_process(argv: &[String]) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(&argv[0]);
    #[cfg(windows)]
    if argv[0] == "cmd" {
        c.raw_arg(format!("/S /C \"{}\"", argv.last().unwrap()));
    } else {
        c.args(&argv[1..]);
    }
    #[cfg(not(windows))]
    c.args(&argv[1..]);
    c
}

/// A security-intermediary binary resolved from a fixed system location.
/// The device/inode pair is recorded when the path is validated so callers do
/// not silently swap to a different file at the same path.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
#[derive(Clone, Debug)]
struct TrustedSystemBinary {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
impl TrustedSystemBinary {
    fn verify_unchanged(&self) -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(&self.path)?;
            anyhow::ensure!(
                meta.dev() == self.dev && meta.ino() == self.ino,
                "trusted binary {} changed after validation",
                self.path.display()
            );
        }
        #[cfg(not(unix))]
        anyhow::ensure!(self.path.is_file(), "{} is not a file", self.path.display());
        Ok(())
    }

    fn command(&self) -> anyhow::Result<std::process::Command> {
        self.verify_unchanged()?;
        Ok(std::process::Command::new(&self.path))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn validate_trusted_system_binary(path: &Path) -> anyhow::Result<TrustedSystemBinary> {
    anyhow::ensure!(path.is_absolute(), "{} is not absolute", path.display());
    let real = crate::winpath::canonicalize(path)?;
    let meta = std::fs::metadata(&real)?;
    anyhow::ensure!(meta.is_file(), "{} is not a regular file", real.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(meta.uid() == 0, "{} is not root-owned", real.display());
        anyhow::ensure!(
            meta.mode() & 0o022 == 0,
            "{} is writable by group or other users",
            real.display()
        );
        anyhow::ensure!(
            meta.mode() & 0o111 != 0,
            "{} is not executable",
            real.display()
        );
        for dir in real.ancestors().skip(1) {
            let meta = std::fs::metadata(dir)?;
            anyhow::ensure!(
                meta.uid() == 0 && meta.mode() & 0o022 == 0,
                "trusted binary directory {} is not root-controlled",
                dir.display()
            );
        }
        Ok(TrustedSystemBinary {
            path: real,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    Ok(TrustedSystemBinary { path: real })
}

/// Resolve a security-boundary helper without consulting the session's PATH.
/// Only fixed system locations are candidates, and each must be a root-owned,
/// non-group/world-writable executable beneath root-controlled directories.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn trusted_system_binary(name: &str, candidates: &[&str]) -> anyhow::Result<TrustedSystemBinary> {
    let mut reasons = Vec::new();
    for candidate in candidates {
        match validate_trusted_system_binary(Path::new(candidate)) {
            Ok(binary) => return Ok(binary),
            Err(e) => reasons.push(format!("{candidate}: {e:#}")),
        }
    }
    anyhow::bail!(
        "no trusted {name} binary found in fixed system locations ({})",
        reasons.join("; ")
    )
}

#[cfg(target_os = "linux")]
fn trusted_bwrap() -> anyhow::Result<TrustedSystemBinary> {
    trusted_system_binary("bwrap", &["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"])
}

#[cfg(target_os = "macos")]
fn trusted_sandbox_exec() -> anyhow::Result<TrustedSystemBinary> {
    trusted_system_binary("sandbox-exec", &["/usr/bin/sandbox-exec"])
}

#[cfg(all(any(target_os = "linux", test), unix))]
fn same_file_identity(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(a), Ok(b)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(all(any(target_os = "linux", test), not(unix)))]
fn same_file_identity(a: &Path, b: &Path) -> bool {
    crate::winpath::canonicalize(a).ok() == crate::winpath::canonicalize(b).ok()
}

/// `NYQ_SANDBOX_HELPER` may name this same binary (a path alias). Any other
/// path is refused so a helper cannot skip Landlock and run the command raw.
/// The helper is never looked up on PATH: it is the canonical absolute path
/// of the already-running nyq executable, pinned by file identity.
#[cfg(any(target_os = "linux", test))]
fn trusted_helper(current: &Path, override_path: Option<&Path>) -> anyhow::Result<PathBuf> {
    let current_real = crate::winpath::canonicalize(current)?;
    anyhow::ensure!(
        current_real.is_absolute(),
        "current nyq executable path is not absolute"
    );
    if let Some(over) = override_path {
        let over_real = crate::winpath::canonicalize(over).unwrap_or_else(|_| over.to_path_buf());
        if !same_file_identity(&current_real, &over_real) {
            anyhow::bail!(
                "NYQ_SANDBOX_HELPER ({}) is not this nyq binary",
                over.display()
            );
        }
    }
    Ok(current_real)
}

#[cfg(target_os = "linux")]
fn wrap(
    policy: &Policy,
    cwd: &Path,
    argv: Vec<String>,
    containment: Option<&Path>,
) -> anyhow::Result<Vec<String>> {
    let current = std::env::current_exe()?;
    let over = std::env::var_os("NYQ_SANDBOX_HELPER").map(PathBuf::from);
    let exe = trusted_helper(&current, over.as_deref())?;
    if let Some(cgroup) = containment.filter(|_| policy.network) {
        let bwrap = trusted_bwrap().map_err(|e| {
            anyhow::anyhow!(
                "bwrap is required for PID-isolated network-enabled commands; refusing to run this network-enabled command uncontained: {e:#}"
            )
        })?;
        if bwrap.command()?.arg("--version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_err() {
            anyhow::bail!("{} did not run; refusing to run this network-enabled command uncontained", bwrap.path.display());
        }
        let helper = linux::helper_args(&exe, &writable_roots(policy, cwd), policy, argv, None);
        let mut wrapped = vec![
            bwrap.path.display().to_string(), "--dev-bind".into(), "/".into(), "/".into(),
            "--proc".into(), "/proc".into(), "--unshare-pid".into(), "--die-with-parent".into(),
            "--chdir".into(), cwd.display().to_string(), "--".into(),
        ];
        wrapped.extend(helper);
        let mut outer = vec![
            "/bin/sh".to_string(), "-c".into(),
            r#"printf %s $$ > "$1/cgroup.procs" || exit 126; shift; exec "$@""#.into(),
            "sh".into(), cgroup.display().to_string(),
        ];
        outer.extend(wrapped);
        return Ok(outer);
    }
    Ok(linux::helper_args(
        &exe,
        &writable_roots(policy, cwd),
        policy,
        argv,
        containment,
    ))
}

#[cfg(target_os = "macos")]
fn wrap(
    policy: &Policy,
    cwd: &Path,
    argv: Vec<String>,
    _containment: Option<&Path>,
) -> anyhow::Result<Vec<String>> {
    let writable = writable_roots(policy, cwd);
    let discovered = if policy.git_writable && !policy.hide_git_credentials {
        GitTargets::default()
    } else {
        git_targets(cwd, &writable)
    };
    let mut credentials = if policy.expose_credentials {
        Vec::new()
    } else {
        credential_paths()
    };
    if policy.hide_git_credentials {
        credentials.extend(discovered.unreadable.iter().cloned());
    }
    let git = if policy.git_writable {
        GitTargets::default()
    } else {
        discovered
    };
    let hide = !policy.expose_credentials || policy.hide_git_credentials;
    let sandbox_exec = trusted_sandbox_exec()?;
    let mut v = vec![
        sandbox_exec.path.display().to_string(),
        "-p".into(),
        seatbelt_profile_with_credentials(
            &writable,
            policy.network,
            &git,
            hide,
            policy.macos_allow_pasteboard,
            &credentials,
        ),
    ];
    v.extend(argv);
    Ok(v)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn wrap(
    _policy: &Policy,
    _cwd: &Path,
    _argv: Vec<String>,
    _containment: Option<&Path>,
) -> anyhow::Result<Vec<String>> {
    anyhow::bail!("sandboxing is not supported on this platform")
}

/// A macOS Seatbelt (SBPL) profile allowing writes only under `roots`.
/// `git.required`/`git.readonly` list the `.git` paths that stay read-only
/// and `git.pin` the directories that must not be moved aside; deny rules
/// come last because Seatbelt lets later rules win.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn seatbelt_profile(
    roots: &[PathBuf],
    network: bool,
    git: &GitTargets,
    hide_credentials: bool,
    macos_allow_pasteboard: bool,
) -> String {
    seatbelt_profile_with_credentials(
        roots,
        network,
        git,
        hide_credentials,
        macos_allow_pasteboard,
        &credential_paths(),
    )
}

fn seatbelt_profile_with_credentials(
    roots: &[PathBuf],
    network: bool,
    git: &GitTargets,
    hide_credentials: bool,
    macos_allow_pasteboard: bool,
    credentials: &[PathBuf],
) -> String {
    let quote = |p: &Path| {
        format!(
            "\"{}\"",
            p.display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        )
    };
    // Each filter needs its own rule: multiple filters in one SBPL rule are
    // conjunctive, so no single mach lookup or exec would ever match them all.
    // `(allow default)` keeps ordinary file and IPC access. Process execution
    // is then denied and re-opened only for toolchain directories. Later rules
    // win, so the basename deny after those allows covers a copy in the
    // workspace as well as the original path.
    let mut s = String::from(
        "(version 1)\n(allow default)\n(deny appleevent-send)\n(deny lsopen)\n(deny authorization-right-obtain)\n(deny process-exec)\n",
    );
    for dir in exec_allow_dirs(roots) {
        s.push_str(&format!("(allow process-exec (subpath {}))\n", quote(&dir)));
    }
    let mut services = vec![
        "com.apple.coreservices.launchservicesd",
        // Modern LaunchServices open requests are proxied through
        // CoreServices/CoreServicesUIAgent even when the legacy lsd endpoints
        // are unreachable. These service denies are the confinement boundary;
        // process-name denies below are only defense in depth.
        "com.apple.CoreServices.coreservicesd",
        "com.apple.coreservices.quarantine-resolver",
        "com.apple.coreservices.code-evaluation",
        // Apple Events are the automation confused-deputy path used by
        // osascript, shortcuts and automator. The operation itself is denied
        // above; deny its broker service as a coherent second layer.
        "com.apple.coreservices.appleevents",
        // Keychain services stay denied even when the network is on. trustd
        // is how SecureTransport checks certificates, so it is denied only
        // while the network is off. The keychain boundary is the coherent set
        // of Security.framework IPC endpoints, not merely the `security` CLI
        // or the keychain database files.
        "com.apple.SecurityServer",
        "com.apple.securityd",
        "com.apple.secd",
        "com.apple.security.keychaind",
        "com.apple.security.agent",
        "com.apple.security.agent.login",
        "com.apple.security.authhost",
        // authd and LocalAuthentication/CoreAuthentication mediate rights,
        // prompts and pre-login credential material outside the process. Tools
        // that deliberately call Authorization Services fail closed here rather
        // than acting through those unsandboxed system mediators.
        "com.apple.authd",
        "com.apple.CoreAuthentication.agent",
        "com.apple.CoreAuthentication.daemon",
        // The setuid authorization trampoline is the remaining path around
        // authd/CoreAuthentication: deny both its Mach endpoint and executable.
        "com.apple.security.authtrampoline",
        // Smartcard/token keychain items are exposed through ctkd rather than
        // by reading a keychain file in the client process.
        "com.apple.ctkd.token-client",
    ];
    if !network {
        services.extend(["com.apple.trustd", "com.apple.trustd.agent"]);
    }
    for service in services {
        s.push_str(&format!("(deny mach-lookup (global-name \"{service}\"))\n"));
    }
    // securityd has release- and operation-specific endpoints (for example
    // securityd.xpc, securityd.general and securityd.systemkeychain). Deny the
    // family as well as the exact legacy service so a future endpoint cannot
    // re-open the keychain confused-deputy path.
    s.push_str(
        "(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.securityd\\\\..*\"))\n",
    );
    if !macos_allow_pasteboard {
        // The pasteboard is a user-session credential read and a silent
        // exfiltration handoff. `com.apple.pasteboard.1` is the long-standing
        // service; the family regex covers numbered variants without opening
        // unrelated services. The user-level macos_allow_pasteboard setting
        // omits these denies when a workflow genuinely needs clipboard IPC.
        s.push_str(
            "(deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n",
        );
        s.push_str(
            "(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.pasteboard\\\\..*\"))\n",
        );
    }
    // LaunchServices exposes a family of per-user lsd services rather than a
    // stable set of individual names. The family includes openurl/open and
    // the database mutation services; deny the whole prefix so a workspace
    // helper or allowed interpreter cannot ask LaunchServices to open a URL
    // in an unsandboxed browser. Compilers, git, editors and package managers
    // do not use these services in ordinary CLI operation; the GUI-oriented
    // open/osascript/launchctl helpers are already refused below.
    s.push_str(
        "(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.lsd\\\\..*\"))\n",
    );
    // launchctl and any other client submit jobs through these bootstrap
    // domains. Normal posix_spawn neither looks them up nor creates a launchd
    // job, so the operation deny does not affect ordinary dev tools.
    s.push_str(
        "(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.xpc\\\\.launchd\\\\.domain\\\\.\"))\n",
    );
    s.push_str("(deny job-creation)\n");
    s.push_str("(deny file-write*)\n(allow file-write*");
    for r in roots {
        let kind = if r.is_dir() { "subpath" } else { "literal" };
        s.push_str(&format!(" ({kind} {})", quote(r)));
    }
    s.push_str(")\n");
    if !network {
        // `(deny network*)` includes unix sockets. Re-allowing them was an
        // escape through host daemons such as the Docker socket. The
        // `unix_sockets` escape hatch is Linux-only (seccomp); a static
        // profile cannot carve AF_UNIX back out safely.
        s.push_str("(deny network*)\n");
    }
    if hide_credentials {
        let mut has = false;
        for p in credentials {
            if !has {
                s.push_str("(deny file-read*");
                has = true;
            }
            s.push_str(&format!(" (literal {}) (subpath {})", quote(p), quote(p)));
        }
        if has {
            s.push_str(")\n");
        }
    }
    let readonly = git
        .required
        .iter()
        .map(|(p, _)| p)
        .chain(git.readonly.iter());
    let mut has_ro = false;
    for p in readonly {
        if !has_ro {
            s.push_str("(deny file-write*");
            has_ro = true;
        }
        s.push_str(&format!(" (literal {}) (subpath {})", quote(p), quote(p)));
    }
    if has_ro {
        s.push_str(")\n");
    }
    if !git.pin.is_empty() || !git.links.is_empty() {
        // Seatbelt cannot self-bind; denying file-write-unlink on the
        // directory node stops `mv .git aside` and `rmdir` the same way the
        // mount-point EBUSY does on Linux. Watched links are listed too:
        // whether the literal matches the link or its target, the rename
        // is refused — and the post-command link check reverts a swap that
        // still gets through.
        s.push_str("(deny file-write-unlink");
        for p in &git.pin {
            s.push_str(&format!(" (literal {})", quote(p)));
        }
        for l in &git.links {
            s.push_str(&format!(" (literal {})", quote(&l.path)));
        }
        s.push_str(")\n");
    }
    // The remaining process-exec denies are deliberately only defense in
    // depth. Basenames are not a confinement boundary: a helper copied under
    // another name may still execute. What makes that copy useless is the set
    // of operation and Mach-service denies above (`lsopen`, LaunchServices,
    // Apple Events, launchd job submission, Keychain IPC and the pasteboard).
    // Scratch directories are not in the exec allow list; these denies keep a
    // same-named copy there refused even if a writable root is also a temp
    // directory.
    for scratch in [
        "/tmp",
        "/private/tmp",
        "/var/tmp",
        "/private/var/tmp",
        "/var/folders",
        "/private/var/folders",
    ] {
        s.push_str(&format!("(deny process-exec (subpath \"{scratch}\"))\n"));
    }
    s.push_str(
        "(deny process-exec (regex \"^/.*/(open|lsopen|osascript|launchctl|lsappinfo|shortcuts|automator|security|security_authtrampoline)$\"))\n",
    );
    s
}

/// Directories a sandboxed command may exec from. System toolchain locations
/// and the workspace are included. Temp directories are not: a copy of
/// `launchctl` or `open` dropped in `/tmp` must not run under its own name.
/// The workspace is included so project and cargo binaries run. Renamed copies
/// there can still execute, so the operation/Mach-service denies — never the
/// basename regex — are the security boundary for their sensitive capabilities.
fn exec_allow_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = [
        "/bin",
        "/usr/bin",
        "/sbin",
        "/usr/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/opt/local/bin",
        "/usr/libexec",
        "/Library/Developer/CommandLineTools/usr/bin",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect::<Vec<_>>();
    if let Some(home) = effective_home() {
        for rel in [
            ".cargo/bin",
            ".rustup/toolchains",
            ".local/bin",
            ".npm-global/bin",
            "Library/pnpm",
        ] {
            dirs.push(home.join(rel));
        }
    }
    for (var, bin) in [
        ("CARGO_HOME", true),
        ("RUSTUP_HOME", false),
        ("NPM_CONFIG_PREFIX", true),
        ("PNPM_HOME", false),
        ("VOLTA_HOME", true),
    ] {
        if let Some(value) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let path = PathBuf::from(value);
            dirs.push(if bin { path.join("bin") } else { path });
        }
    }
    for root in roots {
        if !scratch_exec_root(root) {
            dirs.push(root.clone());
        }
    }
    dirs
}

fn scratch_exec_root(path: &Path) -> bool {
    const ROOTS: &[&str] = &[
        "/tmp",
        "/private/tmp",
        "/var/tmp",
        "/private/var/tmp",
        "/var/folders",
        "/private/var/folders",
    ];
    ROOTS.iter().any(|root| {
        let root = Path::new(root);
        path == root || path.starts_with(root)
    })
}

/// What to do when the requested sandbox cannot be enforced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxUnavailable {
    /// Refuse to start. An explicit `--sandbox` mode, or `--profile ci`
    /// without `--no-sandbox`, takes this path.
    FailClosed,
    /// Warn and run unconfined. The interactive default on a platform with
    /// no sandbox.
    WarnAndDisable,
}

/// `cli_requested` is true when `--sandbox` was passed (any mode).
/// `ci_profile` is `--profile ci`. `acknowledged` is `--no-sandbox` or
/// `--sandbox off`: the user named unconfined execution.
pub fn unavailable_action(
    cli_requested: bool,
    ci_profile: bool,
    acknowledged: bool,
) -> SandboxUnavailable {
    if acknowledged {
        return SandboxUnavailable::WarnAndDisable;
    }
    if cli_requested || ci_profile {
        SandboxUnavailable::FailClosed
    } else {
        SandboxUnavailable::WarnAndDisable
    }
}


/// Whether this backend can enforce network denial for a sandboxed command.
/// This is deliberately cheaper than [`status`]: it checks only the network
/// mechanism, not mount-based `.git` protection.
pub fn network_control_available(policy: &Policy) -> bool {
    if policy.mode == Mode::Off || !policy.network_enforcement {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        return linux::abi().is_some_and(|abi| abi >= 4)
            && linux::seccomp::supported()
            && linux::seccomp::available();
    }
    #[cfg(target_os = "macos")]
    {
        return trusted_sandbox_exec().is_ok();
    }
    #[allow(unreachable_code)]
    false
}

/// Error if the policy can't be enforced on this system.
pub fn check(policy: &Policy) -> Result<(), String> {
    if policy.mode == Mode::Off {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    return linux::abi()
        .map(|_| ())
        .ok_or_else(|| "Landlock is not supported or not enabled in this kernel".into());
    #[cfg(target_os = "macos")]
    return trusted_sandbox_exec()
        .map(|_| ())
        .map_err(|e| format!("trusted /usr/bin/sandbox-exec is unavailable: {e:#}"));
    #[allow(unreachable_code)]
    Err("sandboxing is not supported on this platform".into())
}

/// Which OS facility enforces the sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Landlock,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Seatbelt,
    None,
}

/// How much of the requested policy the backend can actually enforce.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase", tag = "level", content = "reasons")]
pub enum Enforcement {
    /// Every part of the policy is kernel-enforced.
    Full,
    /// The sandbox runs but some aspects are open, with the reasons.
    /// Only the Linux status check produces it: Seatbelt is all-or-nothing.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Partial(Vec<String>),
    /// Nothing is enforced (`--sandbox off` or no usable backend).
    None,
}

/// Machine-readable enforcement report for the banner, doctor and status.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SandboxStatus {
    pub backend: Backend,
    pub enforcement: Enforcement,
}

/// The enforcement level `policy` will get on this system, computed from the
/// Landlock ABI, seccomp and user-namespace availability on Linux, the
/// `sandbox-exec` binary on macOS, and nothing elsewhere.
pub fn status(policy: &Policy) -> SandboxStatus {
    if policy.mode == Mode::Off {
        return SandboxStatus {
            backend: Backend::None,
            enforcement: Enforcement::None,
        };
    }
    #[cfg(target_os = "linux")]
    {
        let Some(abi) = linux::abi() else {
            return SandboxStatus {
                backend: Backend::Landlock,
                enforcement: Enforcement::None,
            };
        };
        let mut reasons = Vec::new();
        if !policy.network {
            if abi < 4 {
                reasons.push(format!("Landlock ABI v{abi} cannot deny TCP"));
            }
            if !(linux::seccomp::supported() && linux::seccomp::available()) {
                reasons.push("no seccomp socket filter: UDP and unix sockets stay open".into());
            }
        }
        if policy.mode == Mode::WorkspaceWrite && !policy.git_writable {
            match linux::git::probe() {
                // The runtime outcome decides: the helper reports whether
                // its mounts applied, so Docker and pre-5.12 kernels show
                // partial instead of silently claiming full.
                Some(Err(e)) => reasons.push(format!(".git protection open: {e}")),
                Some(Ok(())) => {}
                None => {
                    if !linux::git::userns_available() {
                        reasons.push(
                            ".git hooks/config stay writable (user namespaces unavailable)".into(),
                        );
                    }
                }
            }
        }
        return SandboxStatus {
            backend: Backend::Landlock,
            enforcement: if reasons.is_empty() {
                Enforcement::Full
            } else {
                Enforcement::Partial(reasons)
            },
        };
    }
    #[cfg(target_os = "macos")]
    return SandboxStatus {
        backend: Backend::Seatbelt,
        enforcement: if trusted_sandbox_exec().is_ok() {
            Enforcement::Full
        } else {
            Enforcement::None
        },
    };
    #[allow(unreachable_code)]
    SandboxStatus {
        backend: Backend::None,
        enforcement: Enforcement::None,
    }
}

/// One line for the banner.
pub fn describe(policy: &Policy) -> String {
    let mode = match policy.mode {
        Mode::Off => return "sandbox: off — commands run with your full permissions".into(),
        Mode::ReadOnly => "read-only",
        Mode::WorkspaceWrite => "workspace-write",
    };
    let net = if policy.network {
        "network on"
    } else {
        "network off"
    };
    let st = status(policy);
    let engine: String = match st.backend {
        #[cfg(target_os = "linux")]
        Backend::Landlock => linux::abi()
            .map(|abi| format!("landlock v{abi}"))
            .unwrap_or_else(|| "landlock unavailable".into()),
        // Only `status` produces Landlock, and only on Linux; the variant
        // must still be covered here.
        #[cfg(not(target_os = "linux"))]
        Backend::Landlock => "landlock".into(),
        Backend::Seatbelt => "seatbelt".into(),
        Backend::None => "unavailable".into(),
    };
    let level = match st.enforcement {
        Enforcement::Full => "enforcement: full".into(),
        Enforcement::Partial(reasons) => {
            format!("enforcement: partial ({})", reasons.join("; "))
        }
        Enforcement::None => "not enforced".into(),
    };
    format!("sandbox: {mode} · {net} · {level} ({engine})")
}


#[cfg(target_os = "linux")]
pub(crate) use linux::containment::{
    collect_stale_network_containments, prepare_network_containment, revoke_network_containments,
    NetworkContainment,
};
#[cfg(not(target_os = "linux"))]
pub(crate) struct NetworkContainment;
#[cfg(not(target_os = "linux"))]
impl NetworkContainment {
    pub fn path(&self) -> &std::path::Path {
        std::path::Path::new("")
    }
}

/// Apply the policy encoded in `args` to this process, then exec the command.
pub fn helper_main(args: Vec<String>) -> ! {
    #[cfg(target_os = "linux")]
    linux::helper_main(args);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        eprintln!("nyq: sandbox helper is only used on Linux");
        std::process::exit(126)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};

    use landlock::{
        path_beneath_rules, Access, AccessFs, AccessNet, CompatLevel, Compatible, Ruleset,
        RulesetAttr, RulesetCreatedAttr, RulesetStatus, ABI,
    };

    const ABIS: [ABI; 6] = [ABI::V6, ABI::V5, ABI::V4, ABI::V3, ABI::V2, ABI::V1];

    /// Highest Landlock ABI the kernel supports, if any.
    pub fn abi() -> Option<u8> {
        ABIS.iter().zip((1..=6).rev()).find_map(|(abi, n)| {
            Ruleset::default()
                .set_compatibility(CompatLevel::HardRequirement)
                .handle_access(AccessFs::from_all(*abi))
                .and_then(|r| r.create())
                .ok()
                .map(|_| n)
        })
    }

    /// `exe __sandbox [--net] [--unix] [--git-writable] [--git-strict] [--expose-credentials] [--write PATH]... -- argv...`
    pub fn helper_args(
        exe: &Path,
        writable: &[PathBuf],
        policy: &super::Policy,
        argv: Vec<String>,
        containment: Option<&Path>,
    ) -> Vec<String> {
        let mut v = vec![exe.display().to_string(), super::HELPER_ARG.into()];
        if let Some(path) = containment {
            v.push("--cgroup".into());
            v.push(path.display().to_string());
        }
        if policy.network {
            v.push("--net".into());
        }
        if policy.unix_sockets {
            v.push("--unix".into());
        }
        if policy.git_writable {
            v.push("--git-writable".into());
        }
        if policy.git_strict {
            v.push("--git-strict".into());
        }
        if policy.expose_credentials {
            v.push("--expose-credentials".into());
        }
        if policy.hide_git_credentials {
            v.push("--hide-git-credentials".into());
        }
        for w in writable {
            v.push("--write".into());
            v.push(w.display().to_string());
        }
        v.push("--".into());
        v.extend(argv);
        v
    }

    /// What `parse` decodes from the helper arguments.
    pub struct Spec {
        pub writable: Vec<PathBuf>,
        pub network: bool,
        /// Allow AF_UNIX sockets even with the network denied.
        pub unix_sockets: bool,
        /// Leave `.git` metadata (hooks/config) writable.
        pub git_writable: bool,
        /// Refuse to run when `.git` protection cannot be applied.
        pub git_strict: bool,
        /// Leave credential stores readable.
        pub expose_credentials: bool,
        /// Make repository-local git credential material unreadable.
        pub hide_git_credentials: bool,
        /// Probe mode: apply `.git` protection, report, and exit.
        pub git_probe: bool,
        /// cgroup v2 revocation unit the helper joins before spawning the command.
        pub cgroup: Option<PathBuf>,
        pub argv: Vec<String>,
    }

    /// Inverse of `helper_args` (without exe and HELPER_ARG). Also accepts
    /// the internal `--git-probe`, used by the status check.
    pub fn parse(args: &[String]) -> Result<Spec, String> {
        let mut spec = Spec {
            writable: Vec::new(),
            network: false,
            unix_sockets: false,
            git_writable: false,
            git_strict: false,
            expose_credentials: false,
            hide_git_credentials: false,
            git_probe: false,
            cgroup: None,
            argv: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--net" => spec.network = true,
                "--unix" => spec.unix_sockets = true,
                "--git-writable" => spec.git_writable = true,
                "--git-strict" => spec.git_strict = true,
                "--expose-credentials" => spec.expose_credentials = true,
                "--hide-git-credentials" => spec.hide_git_credentials = true,
                "--git-probe" => spec.git_probe = true,
                "--cgroup" => {
                    spec.cgroup = Some(PathBuf::from(it.next().ok_or("--cgroup needs a path")?))
                }
                "--write" => spec
                    .writable
                    .push(PathBuf::from(it.next().ok_or("--write needs a path")?)),
                "--" => {
                    spec.argv = it.cloned().collect();
                    if spec.argv.is_empty() {
                        return Err("no command given".into());
                    }
                    return Ok(spec);
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Err("missing `--` before the command".into())
    }

    fn restrict(writable: &[PathBuf], network: bool) -> Result<RulesetStatus, String> {
        let abi = ABI::V6;
        let mut ruleset = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))
            .map_err(|e| e.to_string())?;
        if !network {
            ruleset = ruleset
                .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp)
                .map_err(|e| e.to_string())?;
        }
        let status = ruleset
            .create()
            .and_then(|r| r.add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi))))
            .and_then(|r| r.add_rules(path_beneath_rules(writable, AccessFs::from_all(abi))))
            .and_then(|r| r.restrict_self())
            .map_err(|e| e.to_string())?;
        Ok(status.ruleset)
    }

    pub fn helper_main(args: Vec<String>) -> ! {
        let fail = |msg: String| -> ! {
            eprintln!("nyq sandbox: {msg}");
            std::process::exit(126)
        };
        let spec = parse(&args).unwrap_or_else(|e| fail(e));
        if let Some(path) = &spec.cgroup {
            join_cgroup(path).unwrap_or_else(|e| fail(e));
        }
        if spec.git_probe {
            // Used by `status()` to learn whether the mount-based `.git`
            // protection really applies here: prints a marker and exits
            // before Landlock, so the answer is about the mounts alone.
            let t = super::git_targets(
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
                &spec.writable,
            );
            match if spec.git_writable {
                Ok(())
            } else {
                git::protect(&t, &[])
            } {
                Ok(()) => {
                    eprintln!("nyq sandbox: git protection available");
                    std::process::exit(0);
                }
                Err(e) => fail(format!(".git metadata protection failed: {e}")),
            }
        }
        // The `.git` links are recorded here (before the command) and
        // re-checked after it exits; the outer nyq process repeats the
        // check for the kill paths it sees.
        let mut masks = if spec.expose_credentials {
            Vec::new()
        } else {
            super::credential_paths()
        };
        // The `.git` links are recorded here (before the command) and
        // re-checked after it exits; the outer nyq process repeats the
        // check for the kill paths it sees. Credential masks apply even when
        // the user opted out of git-metadata protection. Repo-local git
        // credentials remain hidden in CI even when home stores were
        // explicitly exposed: that override is not consent to expose a
        // workflow token persisted inside a pull-request checkout.
        let links = {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            let discovered = if spec.git_writable && !spec.hide_git_credentials {
                super::GitTargets::default()
            } else {
                super::git_targets(&cwd, &spec.writable)
            };
            if spec.hide_git_credentials {
                masks.extend(discovered.unreadable.iter().cloned());
            }
            let targets = if spec.git_writable {
                super::GitTargets::default()
            } else {
                for note in &discovered.notes {
                    eprintln!("nyq sandbox: {note}");
                }
                discovered
            };
            if let Err(e) = git::protect(&targets, &masks) {
                if spec.git_strict || !masks.is_empty() {
                    fail(format!("sandbox protection failed: {e}"));
                }
                eprintln!("nyq sandbox: .git metadata stays writable: {e}");
            }
            if spec.git_writable {
                Vec::new()
            } else {
                targets.links
            }
        };
        match restrict(&spec.writable, spec.network) {
            Ok(RulesetStatus::NotEnforced) => {
                fail("Landlock is not enforced by this kernel; refusing to run unconfined".into())
            }
            Ok(_) => {}
            Err(e) => fail(e),
        }
        // Internet access and host credential-broker access are separate
        // decisions. Even with TCP enabled, AF_UNIX stays closed unless the
        // explicit unix-socket escape hatch is active; otherwise ssh-agent,
        // Secret Service and gpg-agent sockets remain ambient push credentials.
        if !spec.network || !spec.unix_sockets {
            match seccomp::deny_sockets(spec.unix_sockets, spec.network) {
                // On an architecture the filter does not cover, run anyway
                // (Landlock still applies); the status report says partial.
                Err(e) if !seccomp::supported() => {
                    eprintln!("nyq sandbox: {e}; UDP and unix sockets stay open")
                }
                Err(e) => fail(e),
                Ok(()) => {}
            }
        }
        // The command runs as a child (not exec) so the link check still
        // runs when it exits abnormally; the status — or the signal — is
        // propagated back unchanged.
        #[cfg(any(test, debug_assertions))]
        if std::env::var_os("NYQ_FAULT_SANDBOX_HELPER").is_some() {
            std::process::abort();
        }
        let mut child = match std::process::Command::new(&spec.argv[0])
            .args(&spec.argv[1..])
            .spawn()
        {
            Ok(c) => c,
            Err(e) => fail(format!("{}: {e}", spec.argv[0])),
        };
        let status = child
            .wait()
            .unwrap_or_else(|e| fail(format!("waiting for {}: {e}", spec.argv[0])));
        for note in super::verify_links(&links) {
            eprintln!("nyq sandbox: {note}");
        }
        match status.code() {
            Some(code) => std::process::exit(code),
            None => {
                use std::os::unix::process::ExitStatusExt;
                if let Some(sig) = status.signal() {
                    // Die the same way so callers see the real status.
                    unsafe {
                        libc::signal(sig, libc::SIG_DFL);
                        libc::kill(libc::getpid(), sig);
                    }
                }
                std::process::exit(1);
            }
        }
    }


    /// cgroup v2 network-revocation units. Every unit is created below nyq's
    /// own delegated cgroup and is joined by the trusted helper before user
    /// code starts. Landlock then prevents that code from moving itself out
    /// through cgroupfs. Killing the unit catches descendants irrespective of
    /// later setsid/setpgid calls.
    pub mod containment {
        use std::path::{Path, PathBuf};
        use std::sync::{Arc, LazyLock, Mutex};

        struct Entry {
            id: u64,
            path: PathBuf,
            latch: Arc<std::sync::atomic::AtomicBool>,
            retired: bool,
        }

        static ENTRIES: LazyLock<Mutex<Vec<Entry>>> = LazyLock::new(Default::default);
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        static SESSION: LazyLock<String> = LazyLock::new(|| {
            uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
        });

        /// A live unit. Dropping it kills any descendants still inside; this
        /// deliberately makes network authority coterminous with the command
        /// rather than with detached children it may have spawned.
        pub struct NetworkContainment {
            id: u64,
            path: PathBuf,
            finished: bool,
        }

        impl NetworkContainment {
            pub fn path(&self) -> &Path {
                &self.path
            }

            fn finish(&mut self) {
                if self.finished {
                    return;
                }
                self.finished = true;
                let _ = revoke_path(&self.path, std::time::Duration::from_millis(200));
                retire(self.id);
            }
        }

        impl Drop for NetworkContainment {
            fn drop(&mut self) {
                self.finish();
            }
        }

        fn entries() -> std::sync::MutexGuard<'static, Vec<Entry>> {
            ENTRIES.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn current_cgroup() -> std::io::Result<PathBuf> {
            let text = std::fs::read_to_string("/proc/self/cgroup")?;
            let Some(path) = text.lines().find_map(|line| {
                let mut parts = line.splitn(3, ':');
                (parts.next() == Some("0") && parts.next() == Some(""))
                    .then(|| parts.next().unwrap_or("/"))
            }) else {
                return Err(std::io::Error::other("no cgroup v2 entry in /proc/self/cgroup"));
            };
            if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
                return Err(std::io::Error::other("cgroup v2 is not mounted at /sys/fs/cgroup"));
            }
            Ok(Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')))
        }

        fn empty(path: &Path) -> bool {
            std::fs::read_to_string(path.join("cgroup.procs"))
                .map(|p| p.trim().is_empty())
                .unwrap_or(true)
        }

        fn prune() {
            let mut entries = entries();
            entries.retain(|entry| {
                if !entry.retired {
                    return true;
                }
                if entry.path.exists() && !empty(&entry.path) {
                    return true;
                }
                if entry.path.exists() {
                    let _ = std::fs::remove_dir(&entry.path);
                }
                !entry.path.exists()
            });
        }

        fn retire(id: u64) {
            let mut entries = entries();
            if let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) {
                entry.retired = true;
            }
            drop(entries);
            prune();
        }

        fn kill_path(path: &Path) {
            let _ = std::fs::write(path.join("cgroup.kill"), "1");
        }

        fn frozen(path: &Path) -> bool {
            std::fs::read_to_string(path.join("cgroup.events"))
                .map(|events| events.lines().any(|line| line == "frozen 1"))
                .unwrap_or(false)
        }

        /// Kill a unit with a bounded freeze/retry protocol. Freezing first
        /// closes the fork race of a single `cgroup.kill` iteration on kernels
        /// without the very latest cgroup fix; the kill write itself also
        /// reaches frozen tasks. Poll because cgroup death is asynchronous.
        /// A unit that remains nonempty is left frozen where possible rather
        /// than being mistaken for cleaned up.
        fn revoke_path(path: &Path, timeout: std::time::Duration) -> bool {
            let freeze = path.join("cgroup.freeze");
            let freezing = std::fs::write(&freeze, "1").is_ok();
            if freezing {
                for _ in 0..20 {
                    if frozen(path) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            let deadline = std::time::Instant::now() + timeout;
            loop {
                kill_path(path);
                if empty(path) {
                    return true;
                }
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        /// Linux's per-boot process start time (field 22 of `/proc/pid/stat`).
        /// Unlike a pid, this cannot be reused by an unrelated later process.
        fn proc_starttime(pid: u32) -> Option<u64> {
            let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let close = text.rfind(')')?;
            text.get(close + 2..)?
                .split_whitespace()
                .nth(19)
                .and_then(|field| field.parse().ok())
        }

        /// The legacy (`nyq-net`) or versioned (`nyq-net2`, and later
        /// `nyq-net<N>`) unit prefix. Matching is deliberately structural: a
        /// name such as `nyq-network-test` is not a nyq containment unit,
        /// while a future numeric version is still stale-GC eligible even if
        /// this build cannot authenticate its owner format.
        fn unit_prefix(name: &str) -> bool {
            if name.strip_prefix("nyq-net-").is_some() {
                return true;
            }
            let Some(rest) = name.strip_prefix("nyq-net") else {
                return false;
            };
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            digits > 0 && rest.as_bytes().get(digits) == Some(&b'-')
        }

        /// True only when the pid embedded in a versioned unit name is alive
        /// and has the same start time recorded at unit creation. Older unit
        /// names, future versions and unreadable/mismatched processes are
        /// unauthenticated, so callers prefer revocation over preserving a
        /// possibly reused pid.
        fn authenticated_owner_alive(name: &str) -> bool {
            let Some(rest) = name.strip_prefix("nyq-net2-") else {
                return false;
            };
            let mut parts = rest.split('-');
            let Some(pid) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
                return false;
            };
            let Some(start) = parts.next().and_then(|p| p.parse::<u64>().ok()) else {
                return false;
            };
            let (Some(session), Some(id), None) = (parts.next(), parts.next(), parts.next()) else {
                return false;
            };
            if session.is_empty() || id.parse::<u64>().is_err() {
                return false;
            }
            Path::new("/proc").join(pid.to_string()).exists()
                && proc_starttime(pid) == Some(start)
        }

        /// Kill and remove stale nyq units left by an earlier process. The
        /// random per-process session component prevents a live unit in this
        /// process from being mistaken for a stale one; a SIGKILLed nyq cannot
        /// have retired its units, so even nonempty units are killed first.
        pub fn collect_stale() -> usize {
            let Ok(parent) = current_cgroup() else { return 0 };
            collect_stale_in(&parent)
        }

        fn collect_stale_in(parent: &Path) -> usize {
            let Ok(read) = std::fs::read_dir(parent) else { return 0 };
            let self_start = proc_starttime(std::process::id()).unwrap_or(0);
            let current = format!(
                "nyq-net2-{}-{self_start}-{}-",
                std::process::id(),
                SESSION.as_str()
            );
            let mut cleaned = 0;
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !unit_prefix(&name) || name.starts_with(&current) {
                    continue;
                }
                // A live owner must be authenticated by pid plus per-boot
                // start time. If pid reuse or an older/unversioned name makes
                // identity ambiguous, prefer revoking the nyq unit.
                if authenticated_owner_alive(&name) {
                    continue;
                }
                let path = entry.path();
                if revoke_path(&path, std::time::Duration::from_millis(250)) && empty(&path) {
                    let _ = std::fs::remove_dir(&path);
                }
                cleaned += 1;
            }
            cleaned
        }

        /// Create and register a unit. Failure must close the command path:
        /// without this unit a detached descendant cannot be revoked reliably.
        pub fn prepare(
            latch: Arc<std::sync::atomic::AtomicBool>,
        ) -> std::io::Result<NetworkContainment> {
            collect_stale();
            prune();
            let parent = current_cgroup()?;
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let self_start = proc_starttime(std::process::id()).unwrap_or(0);
            let path = parent.join(format!(
                "nyq-net2-{}-{self_start}-{}-{id}",
                std::process::id(),
                SESSION.as_str()
            ));
            std::fs::create_dir(&path)?;
            if !path.join("cgroup.kill").exists() {
                let _ = std::fs::remove_dir(&path);
                return Err(std::io::Error::other(
                    "cgroup.kill is unavailable; cannot contain network-enabled commands",
                ));
            }
            entries().push(Entry {
                id,
                path: path.clone(),
                latch,
                retired: false,
            });
            Ok(NetworkContainment {
                id,
                path,
                finished: false,
            })
        }

        pub use self::{
            collect_stale as collect_stale_network_containments, prepare as prepare_network_containment,
            revoke as revoke_network_containments,
        };

        /// Kill every live unit owned by this trust context. Returns how many
        /// units were signaled, including foreground verifier/validator units
        /// that are not in the user-visible background-process table.
        pub fn revoke(latch: &Arc<std::sync::atomic::AtomicBool>) -> usize {
            prune();
            let mut killed = 0;
            {
                let mut entries = entries();
                for entry in entries.iter_mut().filter(|entry| {
                    !entry.retired && Arc::ptr_eq(&entry.latch, latch)
                }) {
                    let _ = revoke_path(&entry.path, std::time::Duration::from_millis(750));
                    entry.retired = true;
                    killed += 1;
                }
            }
            prune();
            killed
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn owner_authentication_uses_process_start_time() {
                let pid = std::process::id();
                let start = proc_starttime(pid).expect("own process start time");
                let live = format!("nyq-net2-{pid}-{start}-session-1");
                assert!(authenticated_owner_alive(&live));
                let wrong_start = format!("nyq-net2-{pid}-{}-session-1", start + 1);
                assert!(!authenticated_owner_alive(&wrong_start));
                let unversioned = format!("nyq-net-{pid}-session-1");
                assert!(!authenticated_owner_alive(&unversioned));
                let malformed = format!("nyq-net2-{pid}-{start}-session-1-extra");
                assert!(!authenticated_owner_alive(&malformed));
            }

            #[test]
            fn unit_prefix_covers_legacy_versioned_and_future_names_only() {
                for name in [
                    "nyq-net-1-session-1",
                    "nyq-net2-1-2-session-1",
                    "nyq-net3-1-2-session-1",
                    "nyq-net10-anything",
                ] {
                    assert!(unit_prefix(name), "{name}");
                }
                for name in [
                    "nyq-network-test",
                    "nyq-netx-1-2-session-1",
                    "nyq-net2x-1-2-session-1",
                    "user-create",
                    "nyq-net2",
                ] {
                    assert!(!unit_prefix(name), "{name}");
                }
            }

            #[test]
            fn stale_gc_matches_versioned_units_across_a_simulated_restart() {
                let tmp = tempfile::tempdir().unwrap();
                let unit = |name: &str| {
                    let path = tmp.path().join(name);
                    std::fs::create_dir(&path).unwrap();
                    std::fs::write(path.join("cgroup.procs"), "").unwrap();
                    std::fs::write(path.join("cgroup.kill"), "").unwrap();
                    path
                };
                // These names belong to a previous nyq process/session: the
                // current process cannot authenticate them, exactly as after
                // a restart of the owner.
                let versioned = unit("nyq-net2-999999-1-oldsession-1");
                let legacy = unit("nyq-net-999999-oldsession-1");
                let future = unit("nyq-net9-999999-future-owner-shape");
                let unrelated = unit("nyq-network-test");
                let lookalike = unit("nyq-net2x-999999-1-oldsession-1");

                let pid = std::process::id();
                let start = proc_starttime(pid).expect("own process start time");
                let live = unit(&format!("nyq-net2-{pid}-{start}-liveession-1"));

                let cleaned = collect_stale_in(tmp.path());
                assert_eq!(cleaned, 3);
                for path in [&versioned, &legacy, &future] {
                    assert_eq!(
                        std::fs::read_to_string(path.join("cgroup.kill")).unwrap(),
                        "1"
                    );
                }
                for path in [&unrelated, &lookalike, &live] {
                    assert_eq!(
                        std::fs::read_to_string(path.join("cgroup.kill")).unwrap(),
                        ""
                    );
                }
            }
        }
    }

    fn join_cgroup(path: &Path) -> Result<(), String> {
        std::fs::write(
            path.join("cgroup.procs"),
            std::process::id().to_string(),
        )
        .map_err(|e| format!("join cgroup {}: {e}", path.display()))
    }

    /// seccomp-bpf that makes `socket()` fail with EACCES for AF_INET,
    /// AF_INET6 (any type, so UDP too) and, unless the policy allows it,
    /// AF_UNIX. Landlock can only gate TCP; this closes the UDP and
    /// unix-socket gaps. `io_uring` could repeat `socket()` in the kernel
    /// (`IORING_OP_SOCKET`) without ever calling the syscall, so its three
    /// setup/enter/register syscalls fail with EPERM as well. `socketpair()`
    /// stays allowed: it only creates an already-connected anonymous pair —
    /// there is no address to reach the host with. The filter is installed
    /// via `prctl(PR_SET_NO_NEW_PRIVS)` + `seccomp(SECCOMP_SET_MODE_FILTER)`
    /// with a hand-written BPF program checked against the build
    /// architecture.
    pub mod seccomp {
        /// The socket filter has checked syscall numbers and audit arches for
        /// x86_64 and aarch64 only.
        pub fn supported() -> bool {
            cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
        }

        /// Kernel supports the `seccomp()` syscall (Linux 3.17+).
        pub fn available() -> bool {
            const SECCOMP_GET_ACTION_AVAIL: libc::c_uint = 2;
            let action = libc::SECCOMP_RET_ALLOW;
            unsafe {
                libc::syscall(
                    libc::SYS_seccomp,
                    SECCOMP_GET_ACTION_AVAIL,
                    0,
                    &action as *const _ as usize,
                ) == 0
            }
        }

        #[cfg(target_arch = "x86_64")]
        const AUDIT_ARCH: u32 = 0xC000_003E; // AUDIT_ARCH_X86_64
        #[cfg(target_arch = "aarch64")]
        const AUDIT_ARCH: u32 = 0xC000_00B7; // AUDIT_ARCH_AARCH64

        /// Build the BPF program for the socket filter. `allow_unix` leaves
        /// AF_UNIX open. Kept separate from installation so tests can
        /// interpret the program.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        fn filter_program(allow_unix: bool, allow_inet: bool) -> Vec<libc::sock_filter> {
            const EACCES: u32 = 13;
            const EPERM: u32 = 1;

            // seccomp_data offsets: nr @0, arch @4, args[0] @16 (little-endian).
            const OFF_NR: u32 = 0;
            const OFF_ARCH: u32 = 4;
            const OFF_ARG0_LO: u32 = 16;

            const BPF_LD: u16 = 0x00;
            const BPF_W: u16 = 0x00;
            const BPF_ABS: u16 = 0x20;
            const BPF_JMP: u16 = 0x05;
            const BPF_JEQ: u16 = 0x10;
            const BPF_K: u16 = 0x00;
            const BPF_RET: u16 = 0x06;

            let stmt = |code: u16, k: u32| libc::sock_filter {
                code,
                jt: 0,
                jf: 0,
                k,
            };
            let jeq = |k: u32, jt: u8, jf: u8| libc::sock_filter {
                code: BPF_JMP | BPF_JEQ | BPF_K,
                jt,
                jf,
                k,
            };

            // io_uring issues IORING_OP_SOCKET (and bind/connect/accept) inside
            // the kernel during io_uring_enter, never touching socket() — it
            // bypassed the family check and reached the host over UDP and unix
            // sockets. Fail all three io_uring syscalls with EPERM when the
            // network is off. Numbers are 425/426/427 on both x86_64 and
            // aarch64 (asm-generic). On x86_64 the x32 ABI reuses the same
            // numbers with __X32_SYSCALL_BIT set; deny that variant too.
            let mut uring_nrs = vec![425u32, 426, 427];
            #[cfg(target_arch = "x86_64")]
            for nr in [425u32, 426, 427] {
                uring_nrs.push(nr | 0x4000_0000);
            }
            // socketpair() stays allowed: it only makes a connected AF_UNIX
            // pair and cannot name or reach a host socket.
            let mut socket_nrs = vec![libc::SYS_socket as u32];
            #[cfg(target_arch = "x86_64")]
            socket_nrs.push((libc::SYS_socket as u32) | 0x4000_0000);
            let mut denied = Vec::new();
            if !allow_inet {
                denied.extend([libc::AF_INET as u32, libc::AF_INET6 as u32]);
            }
            if !allow_unix {
                denied.push(libc::AF_UNIX as u32);
            }
            let (n, k, m) = (socket_nrs.len(), uring_nrs.len(), denied.len());
            let allow1 = 3 + n + k; // ret ALLOW after the nr checks
            let domain = allow1 + 1; // `ld args[0]` — only reached for socket()
            let allow2 = domain + 1 + m;
            let eacces = allow2 + 1;
            let eperm = eacces + 1;
            let kill = eperm + 1;

            let mut f = Vec::with_capacity(kill + 1);
            f.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH));
            // Wrong architecture (e.g. i386 compat, where socket() rides
            // socketcall): kill rather than risk a bypass.
            f.push(jeq(AUDIT_ARCH, 0, (kill - 2) as u8));
            f.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));
            for (i, nr) in socket_nrs.iter().enumerate() {
                // A match jumps to the domain checks; a mismatch falls
                // through to the next nr check, then to io_uring checks.
                f.push(jeq(*nr, (domain - (3 + i) - 1) as u8, 0));
            }
            for (i, nr) in uring_nrs.iter().enumerate() {
                // io_uring is denied outright: its socket ops never call
                // socket(), so checking the family cannot help.
                f.push(jeq(*nr, (eperm - (3 + n + i) - 1) as u8, 0));
            }
            f.push(stmt(BPF_RET | BPF_K, libc::SECCOMP_RET_ALLOW));
            // args[0] is the socket domain; the kernel reads an int, so the
            // low 32 bits decide. Matching only the low word also denies a
            // domain smuggled in the high bits.
            f.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
            for (j, dom) in denied.iter().enumerate() {
                f.push(jeq(*dom, (m - j) as u8, 0));
            }
            f.push(stmt(BPF_RET | BPF_K, libc::SECCOMP_RET_ALLOW));
            f.push(stmt(BPF_RET | BPF_K, libc::SECCOMP_RET_ERRNO | EACCES));
            f.push(stmt(BPF_RET | BPF_K, libc::SECCOMP_RET_ERRNO | EPERM));
            f.push(stmt(BPF_RET | BPF_K, libc::SECCOMP_RET_KILL_PROCESS));
            f
        }

        /// Install the socket filter. `allow_unix` leaves AF_UNIX open.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        pub fn deny_sockets(allow_unix: bool, allow_inet: bool) -> Result<(), String> {
            let f = filter_program(allow_unix, allow_inet);
            let prog = libc::sock_fprog {
                len: f.len() as u16,
                filter: f.as_ptr() as *mut libc::sock_filter,
            };
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err("PR_SET_NO_NEW_PRIVS failed".into());
                }
                if libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, 0, &prog) != 0 {
                    return Err(format!(
                        "seccomp filter install failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(())
        }

        /// Other architectures have no checked syscall numbers; the command
        /// still runs under Landlock and the status report says partial.
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        pub fn deny_sockets(_allow_unix: bool, _allow_inet: bool) -> Result<(), String> {
            let _ = available();
            Err("seccomp socket filter is not built for this architecture".into())
        }

        #[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
        mod tests {
            use super::*;

            /// Run the built program against a fake seccomp_data (nr, arch,
            /// args[0]) and return the SECCOMP_RET_* value it produces.
            /// Only the three opcodes the filter emits are interpreted.
            fn run(prog: &[libc::sock_filter], nr: u32, arch: u32, arg0: u64) -> u32 {
                let mut data = [0u8; 64];
                data[0..4].copy_from_slice(&nr.to_le_bytes());
                data[4..8].copy_from_slice(&arch.to_le_bytes());
                data[16..24].copy_from_slice(&arg0.to_le_bytes());
                let mut a: u32 = 0;
                let mut pc: usize = 0;
                loop {
                    let ins = &prog[pc];
                    match ins.code {
                        // ld [k]
                        0x20 => {
                            a = u32::from_le_bytes(
                                data[ins.k as usize..ins.k as usize + 4].try_into().unwrap(),
                            );
                            pc += 1;
                        }
                        // jeq k
                        0x15 => {
                            pc += 1 + if a == ins.k { ins.jt } else { ins.jf } as usize;
                        }
                        // ret k
                        0x06 => return ins.k,
                        c => panic!("unexpected opcode {c:#x}"),
                    }
                }
            }

            const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
            const EACCES_RET: u32 = libc::SECCOMP_RET_ERRNO | 13;
            const EPERM_RET: u32 = libc::SECCOMP_RET_ERRNO | 1;
            const KILL_RET: u32 = libc::SECCOMP_RET_KILL_PROCESS;

            #[test]
            fn io_uring_syscalls_fail_with_eperm() {
                let prog = filter_program(false, false);
                for nr in [425u32, 426, 427] {
                    assert_eq!(run(&prog, nr, AUDIT_ARCH, 0), EPERM_RET, "nr {nr}");
                }
                #[cfg(target_arch = "x86_64")]
                for nr in [425u32 | 0x4000_0000, 426 | 0x4000_0000, 427 | 0x4000_0000] {
                    assert_eq!(run(&prog, nr, AUDIT_ARCH, 0), EPERM_RET, "x32 nr {nr:#x}");
                }
                // A wrong-arch trap still kills rather than bypass.
                assert_eq!(run(&prog, 425, 0x4000_0028, 0), KILL_RET);
            }

            #[test]
            fn socket_family_and_other_calls_unchanged() {
                let prog = filter_program(false, false);
                let sock = libc::SYS_socket as u32;
                assert_eq!(
                    run(&prog, sock, AUDIT_ARCH, libc::AF_INET as u64),
                    EACCES_RET
                );
                assert_eq!(
                    run(&prog, sock, AUDIT_ARCH, libc::AF_INET6 as u64),
                    EACCES_RET
                );
                assert_eq!(
                    run(&prog, sock, AUDIT_ARCH, libc::AF_UNIX as u64),
                    EACCES_RET
                );
                // Non-denied families (NETLINK) and unrelated calls pass.
                assert_eq!(run(&prog, sock, AUDIT_ARCH, libc::AF_NETLINK as u64), ALLOW);
                assert_eq!(run(&prog, libc::SYS_openat as u32, AUDIT_ARCH, 0), ALLOW);
                // socketpair() rides its own syscall and stays allowed.
                assert_eq!(
                    run(&prog, libc::SYS_socketpair as u32, AUDIT_ARCH, 0),
                    ALLOW
                );
                // --unix re-allows AF_UNIX only.
                let prog = filter_program(true, false);
                assert_eq!(run(&prog, sock, AUDIT_ARCH, libc::AF_UNIX as u64), ALLOW);
                assert_eq!(
                    run(&prog, sock, AUDIT_ARCH, libc::AF_INET as u64),
                    EACCES_RET
                );
                // io_uring stays denied: IORING_OP_SOCKET ignores AF_UNIX.
                assert_eq!(run(&prog, 425, AUDIT_ARCH, 0), EPERM_RET);
            }
        }
    }

    /// Read-only bind mounts over `.git` metadata inside a private user+mount
    /// namespace. Landlock grants are union-based, so "writable `.git` minus
    /// hooks/config" is not expressible there; a bind mount can.
    pub mod git {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::path::{Path, PathBuf};

        /// Unprivileged user namespaces look usable on this system (for the
        /// startup report; the helper still does the real check per command).
        pub fn userns_available() -> bool {
            if let Ok(s) = std::fs::read_to_string("/proc/sys/user/max_user_namespaces") {
                if s.trim().parse::<u64>().unwrap_or(0) == 0 {
                    return false;
                }
            }
            for (path, denied) in [
                ("/proc/sys/kernel/unprivileged_userns_clone", "0"),
                (
                    "/proc/sys/kernel/apparmor_restrict_unprivileged_userns",
                    "1",
                ),
                ("/proc/sys/kernel/unprivileged_userns_apparmor_policy", "0"),
            ] {
                if std::fs::read_to_string(path).is_ok_and(|s| s.trim() == denied) {
                    return false;
                }
            }
            true
        }

        fn write_proc(path: &str, value: &str) -> Result<(), String> {
            std::fs::write(path, value).map_err(|e| format!("{path}: {e}"))
        }

        /// Enter a new user+mount namespace with the caller's uid/gid mapped
        /// to themselves, so mounts we create stay private and file access
        /// keeps working as the same user.
        fn enter_namespaces() -> Result<(), String> {
            let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
            if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
                return Err(format!(
                    "unshare user+mount namespace: {}",
                    std::io::Error::last_os_error()
                ));
            }
            write_proc("/proc/self/uid_map", &format!("{uid} {uid} 1"))?;
            write_proc("/proc/self/setgroups", "deny")?;
            write_proc("/proc/self/gid_map", &format!("{gid} {gid} 1"))?;
            // Keep our mounts from propagating to (and leaking into) shared
            // peer mounts outside the namespace.
            if unsafe {
                libc::mount(
                    std::ptr::null(),
                    c"/".as_ptr(),
                    std::ptr::null(),
                    libc::MS_PRIVATE | libc::MS_REC,
                    std::ptr::null(),
                )
            } != 0
            {
                return Err(format!(
                    "make mounts private: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }

        fn c_path(path: &Path) -> Result<CString, String> {
            CString::new(path.as_os_str().as_bytes())
                .map_err(|_| format!("{}: path contains NUL", path.display()))
        }

        /// Re-bind `path` over itself inside the private mount namespace
        /// (open_tree + optional mount_setattr + move_mount). A read-write
        /// self-bind keeps the contents writable but makes the path a mount
        /// point, so `rename`/`rmdir`/`umount` on it fails with EBUSY — this
        /// is what stops `mv .git .git-old` and planting a fresh `.git`.
        /// A symlink can never be a mount point, so for link destinations
        /// `MOVE_MOUNT_T_SYMLINKS` follows the link and the clone lands on
        /// the resolved target instead of failing with EINVAL.
        fn bind(path: &Path, read_only: bool) -> Result<(), String> {
            bind_over(path, path, read_only)
        }

        /// Bind `source` over `target` inside the private mount namespace.
        fn bind_over(source: &Path, target: &Path, read_only: bool) -> Result<(), String> {
            let src = c_path(source)?;
            let dest = c_path(target)?;
            let dest_flags = if target.is_symlink() {
                libc::MOVE_MOUNT_F_EMPTY_PATH | libc::MOVE_MOUNT_T_SYMLINKS
            } else {
                libc::MOVE_MOUNT_F_EMPTY_PATH
            };
            unsafe {
                let tree = libc::syscall(
                    libc::SYS_open_tree,
                    libc::AT_FDCWD,
                    src.as_ptr(),
                    libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC,
                );
                if tree < 0 {
                    return Err(format!(
                        "open_tree {}: {}",
                        source.display(),
                        std::io::Error::last_os_error()
                    ));
                }
                if read_only {
                    let attr = libc::mount_attr {
                        attr_set: libc::MOUNT_ATTR_RDONLY,
                        attr_clr: 0,
                        propagation: 0,
                        userns_fd: 0,
                    };
                    if libc::syscall(
                        libc::SYS_mount_setattr,
                        tree,
                        c"".as_ptr(),
                        libc::AT_EMPTY_PATH,
                        &attr,
                        std::mem::size_of::<libc::mount_attr>(),
                    ) != 0
                    {
                        let e = std::io::Error::last_os_error();
                        libc::close(tree as i32);
                        return Err(format!("mount_setattr {}: {e}", target.display()));
                    }
                }
                if libc::syscall(
                    libc::SYS_move_mount,
                    tree,
                    c"".as_ptr(),
                    libc::AT_FDCWD,
                    dest.as_ptr(),
                    dest_flags,
                ) != 0
                {
                    let e = std::io::Error::last_os_error();
                    libc::close(tree as i32);
                    return Err(format!("move_mount {}: {e}", target.display()));
                }
                libc::close(tree as i32);
            }
            Ok(())
        }

        fn is_git_config_mask(path: &Path) -> bool {
            matches!(
                path.file_name().and_then(|n| n.to_str()),
                Some("config") | Some("config.worktree")
            )
        }

        fn split_config_key(key: &str) -> Option<(&str, Option<&str>, &str)> {
            let first = key.find('.')?;
            let last = key.rfind('.')?;
            if first == last {
                Some((&key[..first], None, &key[last + 1..]))
            } else {
                Some((&key[..first], Some(&key[first + 1..last]), &key[last + 1..]))
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ConfigValueKind {
            Plain,
            Url,
        }

        fn driver_config_key_allowed(section: &str, name: &str) -> bool {
            if name.contains("command") || name.contains("driver") || name.contains("textconv") {
                return false;
            }
            if section == "diff" && matches!(name, "external" | "tool" | "guitool") {
                return false;
            }
            if section == "merge" && matches!(name, "tool" | "guitool") {
                return false;
            }
            true
        }

        /// Copy only configuration needed for local inspection and commits.
        /// Everything unknown is dropped, including network credential helper
        /// configuration, include directives, mail transfer settings and
        /// arbitrary command hooks.
        fn allowed_config_key(key: &str) -> Option<ConfigValueKind> {
            let (section, subsection, name) = split_config_key(key)?;
            let section = section.to_ascii_lowercase();
            let name = name.to_ascii_lowercase();
            match section.as_str() {
                "core" if subsection.is_none() => match name.as_str() {
                    "bare"
                    | "repositoryformatversion"
                    | "filemode"
                    | "ignorecase"
                    | "precomposeunicode"
                    | "logallrefupdates"
                    | "symlinks"
                    | "autocrlf"
                    | "eol"
                    | "safecrlf"
                    | "whitespace"
                    | "abbrev"
                    | "compression"
                    | "loosecompression"
                    | "deltabasecachelimit"
                    | "bigfilethreshold"
                    | "quotepath"
                    | "sparsecheckout"
                    | "sparsecheckoutcone"
                    | "untrackedcache"
                    | "splitindex"
                    | "commitgraph"
                    | "multipackindex" => Some(ConfigValueKind::Plain),
                    _ => None,
                },
                "extensions" if subsection.is_none() => Some(ConfigValueKind::Plain),
                "user" if subsection.is_none() && matches!(name.as_str(), "name" | "email") => {
                    Some(ConfigValueKind::Plain)
                }
                "branch"
                    if subsection.is_some()
                        && matches!(name.as_str(), "remote" | "merge" | "rebase") =>
                {
                    Some(ConfigValueKind::Plain)
                }
                "remote" if subsection.is_some() => match name.as_str() {
                    "fetch" => Some(ConfigValueKind::Plain),
                    "url" | "pushurl" => Some(ConfigValueKind::Url),
                    _ => None,
                },
                "submodule" if subsection.is_some() && name == "url" => {
                    Some(ConfigValueKind::Url)
                }
                "init" if subsection.is_none() && name == "defaultbranch" => {
                    Some(ConfigValueKind::Plain)
                }
                "diff" | "merge" if driver_config_key_allowed(&section, &name) => {
                    Some(ConfigValueKind::Plain)
                }
                "advice" | "status" if subsection.is_none() => Some(ConfigValueKind::Plain),
                "color" => Some(ConfigValueKind::Plain),
                _ => None,
            }
        }

        fn valid_url_scheme(scheme: &str) -> bool {
            let mut chars = scheme.chars();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }

        fn percent_decode_ascii(text: &str) -> String {
            let bytes = text.as_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'%' && i + 2 < bytes.len() {
                    let hex = |b: u8| (b as char).to_digit(16);
                    if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                        out.push((hi * 16 + lo) as u8);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            String::from_utf8_lossy(&out).into_owned()
        }

        fn suspicious_url_path(path: &str) -> bool {
            let decoded = percent_decode_ascii(path).to_ascii_lowercase();
            decoded.split('/').any(|segment| {
                if segment.is_empty() {
                    return false;
                }
                if [
                    "token",
                    "secret",
                    "pass",
                    "key",
                    "credential",
                    "signature",
                    "sig",
                    "auth",
                ]
                .iter()
                .any(|needle| segment.contains(needle))
                {
                    return true;
                }
                segment.len() >= 32
                    && segment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
                    && segment.chars().any(|c| c.is_ascii_alphabetic())
                    && segment.chars().any(|c| c.is_ascii_digit())
            })
        }

        /// Strip URL userinfo rather than trying to distinguish people from
        /// tokens. The scp-like `git@host:path` form therefore becomes
        /// `host:path`: `git` is only a username, but token-as-username is
        /// indistinguishable and network access is outside the local-operation
        /// contract this sanitized copy guarantees.
        fn strip_url_userinfo(value: &str) -> Option<String> {
            if value.chars().any(char::is_whitespace) {
                return None;
            }
            let mut out = value.to_string();
            let mut path_start = None;
            if let Some(pos) = value.find("://") {
                if valid_url_scheme(&value[..pos]) {
                    let authority_start = pos + 3;
                    let rest = &value[authority_start..];
                    let authority_len = rest
                        .find(['/', '?', '#'])
                        .unwrap_or(rest.len());
                    let authority = &rest[..authority_len];
                    if let Some(at) = authority.rfind('@') {
                        let stripped = &authority[at + 1..];
                        if stripped.is_empty() {
                            return None;
                        }
                        path_start = Some(authority_start + stripped.len());
                        out.replace_range(
                            authority_start..authority_start + authority_len,
                            stripped,
                        );
                    } else {
                        path_start = Some(authority_start + authority_len);
                    }
                }
            }
            if path_start.is_none() {
                if let Some(at) = value.find('@') {
                    let userinfo = &value[..at];
                    let rest = &value[at + 1..];
                    if !userinfo.is_empty() && !userinfo.contains('/') && !rest.is_empty() {
                        if let Some(colon) = rest.find(':') {
                            let scp_shape = rest.find('/').is_none_or(|slash| colon < slash);
                            if scp_shape {
                                if colon == 0 {
                                    return None;
                                }
                                out = rest.to_string();
                                path_start = Some(colon + 1);
                            }
                        }
                    }
                }
            }
            if let Some(end) = out.find(['?', '#']) {
                out.truncate(end);
            }
            if let Some(start) = path_start {
                if suspicious_url_path(out.get(start..).unwrap_or_default()) {
                    return None;
                }
            }
            Some(out)
        }

        fn value_has_userinfo(text: &str) -> bool {
            static URL_USERINFO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s/?#"'`<>@]+@"#)
                    .expect("valid URL userinfo pattern")
            });
            if URL_USERINFO.is_match(text) {
                return true;
            }
            text.split_whitespace().any(|word| {
                if word.contains("://") {
                    return false;
                }
                let Some(at) = word.find('@') else {
                    return false;
                };
                let userinfo = &word[..at];
                let rest = &word[at + 1..];
                if userinfo.is_empty() || userinfo.contains('/') {
                    return false;
                }
                let Some(colon) = rest.find(':') else {
                    return false;
                };
                rest.find('/').is_none_or(|slash| colon < slash)
            })
        }

        fn value_has_token_like(text: &str) -> bool {
            crate::tools::redact::scrub_diagnostic(text) != text
        }

        fn sanitized_config_value(kind: ConfigValueKind, value: &[u8]) -> Option<Vec<u8>> {
            let value = if kind == ConfigValueKind::Url {
                let text = std::str::from_utf8(value).ok()?;
                strip_url_userinfo(text)?.into_bytes()
            } else {
                value.to_vec()
            };
            let text = std::str::from_utf8(&value).ok()?;
            if value_has_userinfo(text) || value_has_token_like(text) {
                return None;
            }
            Some(value)
        }

        fn escaped_config_value(value: &[u8]) -> Option<Vec<u8>> {
            let mut out = Vec::with_capacity(value.len() + 2);
            for b in value {
                match *b {
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    b'"' => out.extend_from_slice(b"\\\""),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    0x20..=0xff => out.push(*b),
                    _ => return None,
                }
            }
            Some(out)
        }

        fn render_config_key(out: &mut Vec<u8>, key: &str, value: Option<&[u8]>) -> Option<()> {
            let (section, subsection, name) = split_config_key(key)?;
            out.extend_from_slice(b"[");
            out.extend_from_slice(section.as_bytes());
            if let Some(subsection) = subsection {
                out.extend_from_slice(b" \"");
                for b in subsection.as_bytes() {
                    match *b {
                        b'\\' => out.extend_from_slice(b"\\\\"),
                        b'"' => out.extend_from_slice(b"\\\""),
                        _ => out.push(*b),
                    }
                }
                out.extend_from_slice(b"\"");
            }
            out.extend_from_slice(b"]\n\t");
            out.extend_from_slice(name.as_bytes());
            if let Some(value) = value {
                out.extend_from_slice(b" = \"");
                out.extend_from_slice(&escaped_config_value(value)?);
                out.extend_from_slice(b"\"");
            }
            out.extend_from_slice(b"\n");
            Some(())
        }

        /// Parse `git config --null --list` output and render a sanitized
        /// config. Includes are deliberately not followed: every safe key is
        /// materialized into this one file and include directives themselves
        /// are dropped, so an included file cannot reintroduce credentials.
        pub(super) fn sanitize_config_listing(listing: &[u8]) -> Result<Vec<u8>, String> {
            let mut out = Vec::new();
            for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
                let (key, value) = match record.iter().position(|b| *b == b'\n') {
                    Some(pos) => (&record[..pos], Some(&record[pos + 1..])),
                    None => (record, None),
                };
                let key = std::str::from_utf8(key)
                    .map_err(|_| "git config key is not UTF-8".to_string())?;
                let Some(kind) = allowed_config_key(key) else {
                    continue;
                };
                let value = match value {
                    Some(value) => match sanitized_config_value(kind, value) {
                        Some(value) => Some(value),
                        None => continue,
                    },
                    None => None,
                };
                if render_config_key(&mut out, key, value.as_deref()).is_none() {
                    return Err(format!("cannot safely serialize git config key `{key}`"));
                }
            }
            Ok(out)
        }

        /// A readable git config containing only noncredential keys. Parsing
        /// is delegated to git itself with all other configuration channels
        /// and includes disabled; a parse or serialization failure is fatal
        /// rather than falling back to exposing the original file.
        fn sanitized_git_config(path: &Path) -> Result<Vec<u8>, String> {
            let output = std::process::Command::new("git")
                .args([
                    "config",
                    "--no-includes",
                    "--file",
                ])
                .arg(path)
                .args(["--null", "--list"])
                .env_clear()
                .env("PATH", "/usr/local/bin:/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("LC_ALL", "C")
                .output()
                .map_err(|e| format!("running git config parser for {}: {e}", path.display()))?;
            if !output.status.success() {
                return Err(format!(
                    "git config parser refused {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            sanitize_config_listing(&output.stdout)
        }

        /// Create an unpredictable, private temporary directory. Helpers run
        /// in private PID namespaces, so a pid-based name is both predictable
        /// and collides across concurrent sandboxes. `create` is atomic: an
        /// existing path is never reused.
        pub(super) fn private_tempdir(prefix: &str) -> Result<PathBuf, String> {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let temp = std::env::temp_dir();
            for _ in 0..16 {
                let dir = temp.join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {
                        // mkdir applies the process umask; restore the exact
                        // private mode in case that umask removed owner bits.
                        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                            .map_err(|e| format!("{}: {e}", dir.display()))?;
                        return Ok(dir);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(format!("{}: {e}", dir.display())),
                }
            }
            Err(format!("could not allocate a unique {prefix} temporary directory"))
        }

        /// Pin `targets.pin` with self-binds, bind every read-only path and
        /// over-mount credential stores with inaccessible empty placeholders,
        /// then drop CAP_SYS_ADMIN from the bounding set so the command
        /// cannot undo the mounts.
        pub fn protect(
            targets: &super::super::GitTargets,
            credential_masks: &[PathBuf],
        ) -> Result<(), String> {
            // Capture the cwd before unshare: it points into the original
            // mount, and lookups that start from a stale cwd or dirfd never
            // cross the mounts we stack on top. Re-resolving it after the
            // binds lands the command inside the pinned view.
            let cwd = std::env::current_dir().ok();
            let pins: Vec<PathBuf> = targets.pin.iter().filter(|p| p.is_dir()).cloned().collect();
            let mut mounts = Vec::new();
            for (path, ensure) in &targets.required {
                if !path.exists() {
                    // A missing hooks dir, config or hooksPath could be
                    // created inside the sandbox; make it real first so it
                    // can be bound. If we cannot create it, neither can the
                    // sandboxed command.
                    let created = match ensure {
                        super::super::Ensure::Dir => std::fs::create_dir(path).map(|_| ()),
                        super::super::Ensure::DirAll => std::fs::create_dir_all(path).map(|_| ()),
                        super::super::Ensure::File => std::fs::write(path, ""),
                    };
                    if created.is_err() {
                        continue;
                    }
                }
                mounts.push(path.clone());
            }
            for path in &targets.readonly {
                if path.exists() {
                    mounts.push(path.clone());
                }
            }

            // Prepare one inaccessible placeholder per existing credential
            // path before entering the namespace. The placeholders are bound
            // over the real paths and can then be deleted: the mounts hold
            // their own references.
            let existing: Vec<&PathBuf> = credential_masks
                .iter()
                .filter(|p| std::fs::metadata(p).is_ok())
                .collect();
            let staging = if existing.is_empty() {
                None
            } else {
                Some(private_tempdir("nyq-credential-mask")?)
            };
            let mut masks = Vec::new();
            if let Some(stage) = &staging {
                use std::os::unix::fs::PermissionsExt;
                for (i, target) in existing.iter().enumerate() {
                    let source = stage.join(i.to_string());
                    let is_dir = std::fs::metadata(target)
                        .map(|m| m.is_dir())
                        .unwrap_or(false);
                    if is_dir {
                        std::fs::create_dir(&source)
                            .map_err(|e| format!("{}: {e}", source.display()))?;
                        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o0))
                            .map_err(|e| format!("{}: {e}", source.display()))?;
                    } else if is_git_config_mask(target) {
                        // Git treats an unreadable config as fatal even for
                        // local operations. Bind a readable copy with every
                        // credential-shaped key stripped instead.
                        let sanitized = sanitized_git_config(target)?;
                        std::fs::write(&source, sanitized)
                            .map_err(|e| format!("{}: {e}", source.display()))?;
                        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o400))
                            .map_err(|e| format!("{}: {e}", source.display()))?;
                    } else {
                        std::fs::write(&source, [])
                            .map_err(|e| format!("{}: {e}", source.display()))?;
                        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o0))
                            .map_err(|e| format!("{}: {e}", source.display()))?;
                    }
                    masks.push((source, (*target).clone()));
                }
            }

            if pins.is_empty() && mounts.is_empty() && masks.is_empty() {
                if let Some(stage) = staging {
                    let _ = std::fs::remove_dir_all(stage);
                }
                return Ok(());
            }

            let result = (|| {
                enter_namespaces()?;
                // Pins first: the read-only git binds land inside an
                // already pinned tree.
                for p in &pins {
                    bind(p, false)?;
                }
                for m in &mounts {
                    bind(m, true)?;
                }
                // Credential masks last: `.git/config` is also one of the
                // ordinary read-only git mounts, and the inaccessible mask
                // must win that overlap. A failure here is fatal because
                // Landlock cannot subtract these reads.
                for (source, target) in &masks {
                    bind_over(source, target, true).map_err(|e| {
                        format!("credential-store protection for {}: {e}", target.display())
                    })?;
                }
                // Without CAP_SYS_ADMIN in the bounding set, nothing in the
                // command tree can umount or rebind these paths — even inside
                // a user namespace it creates itself.
                const CAP_SYS_ADMIN: libc::c_int = 21;
                if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, CAP_SYS_ADMIN, 0, 0, 0) } != 0 {
                    return Err(format!(
                        "drop CAP_SYS_ADMIN: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if let Some(dir) = cwd {
                    std::env::set_current_dir(&dir).map_err(|e| {
                        format!("re-enter {} through the mounts: {e}", dir.display())
                    })?;
                }
                Ok(())
            })();
            if let Some(stage) = staging {
                let _ = std::fs::remove_dir_all(stage);
            }
            result
        }

        /// Run `nyq __sandbox --git-probe` in a scratch repo to learn whether
        /// the mount-based `.git` protection really works on this system
        /// (unshare, open_tree, mount_setattr, move_mount — kernel 5.12+).
        /// `None` means the probe could not run — notably under `cargo test`,
        /// where `current_exe` is the test binary, not nyq. The answer is
        /// cached for the process.
        pub fn probe() -> Option<Result<(), String>> {
            static RESULT: std::sync::OnceLock<Option<Result<(), String>>> =
                std::sync::OnceLock::new();
            RESULT.get_or_init(probe_once).clone()
        }

        fn probe_once() -> Option<Result<(), String>> {
            let exe = std::env::current_exe().ok()?;
            let dir = private_tempdir("nyq-gitprobe").ok()?;
            let found = (|| {
                std::fs::create_dir_all(dir.join(".git/hooks")).ok()?;
                std::fs::write(dir.join(".git/config"), "").ok()?;
                let out = std::process::Command::new(exe)
                    .args([super::super::HELPER_ARG, "--git-probe", "--write"])
                    .arg(&dir)
                    .args(["--", "true"])
                    .current_dir(&dir)
                    .output()
                    .ok()?;
                let stderr = String::from_utf8_lossy(&out.stderr);
                if out.status.success() && stderr.contains("git protection available") {
                    Some(Ok(()))
                } else {
                    stderr
                        .lines()
                        .find_map(|l| l.strip_prefix("nyq sandbox: "))
                        .map(|msg| Err(msg.to_string()))
                }
            })();
            let _ = std::fs::remove_dir_all(&dir);
            found
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn args_round_trip() {
            let argv = vec!["bash".to_string(), "-c".into(), "echo --write hi".into()];
            let policy = super::super::Policy {
                network: true,
                unix_sockets: true,
                git_writable: true,
                git_strict: true,
                hide_git_credentials: true,
                ..Default::default()
            };
            let v = helper_args(
                Path::new("/bin/nyq"),
                &[PathBuf::from("/w s")],
                &policy,
                argv.clone(),
                None,
            );
            assert_eq!(&v[..2], ["/bin/nyq", "__sandbox"]);
            let spec = parse(&v[2..]).unwrap();
            assert_eq!(spec.writable, vec![PathBuf::from("/w s")]);
            assert!(spec.network && spec.unix_sockets && spec.git_writable && spec.git_strict);
            assert!(spec.hide_git_credentials);
            assert!(!spec.expose_credentials);
            assert!(!spec.git_probe);
            assert_eq!(spec.argv, argv);
            assert!(parse(&["--net".into()]).is_err());
            assert!(parse(&["--bogus".into(), "--".into(), "x".into()]).is_err());
            let exposed = parse(&["--expose-credentials".into(), "--".into(), "x".into()]).unwrap();
            assert!(exposed.expose_credentials);
        }

        #[test]
        fn private_tempdirs_are_unique_private_and_not_pid_derived() {
            use std::os::unix::fs::PermissionsExt;
            let first = git::private_tempdir("nyq-test-private").unwrap();
            let second = git::private_tempdir("nyq-test-private").unwrap();
            assert_ne!(first, second);
            for dir in [&first, &second] {
                let name = dir.file_name().unwrap().to_string_lossy();
                assert!(name.starts_with("nyq-test-private-"), "{name}");
                assert!(!name.ends_with(&std::process::id().to_string()), "{name}");
                assert_eq!(
                    std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
            let parallel: Vec<PathBuf> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8)
                    .map(|_| scope.spawn(|| git::private_tempdir("nyq-test-private").unwrap()))
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let unique: std::collections::BTreeSet<_> = parallel.iter().collect();
            assert_eq!(unique.len(), parallel.len());
            for dir in [first, second].into_iter().chain(parallel) {
                let _ = std::fs::remove_dir(dir);
            }
        }

        #[test]
        fn git_config_sanitizer_allowlists_local_keys_and_strips_url_userinfo() {
            let listing = concat!(
                "core.repositoryformatversion\n0\0",
                "core.bare\0",
                "core.hookspath\n/evil/hooks\0",
                "core.sshcommand\nssh -i key\0",
                "core.fsmonitor\n/watch\0",
                "core.askpass\n/ask\0",
                "core.gitproxy\n/proxy\0",
                "core.custom\nghp_0123456789abcdefghij\0",
                "core.pager\nless\0",
                "core.editor\n/workspace/editor\0",
                "core.browser\n/workspace/browser\0",
                "core.worktree\n/outside\0",
                "core.excludesfile\n/outside/ignore\0",
                "core.attributesfile\n/outside/attrs\0",
                "init.templatedir\n/workspace/templates\0",
                "user.name\nCI User\0",
                "user.email\nci@example.test\0",
                "user.signingkey\nghp_0123456789abcdefghij\0",
                "init.defaultbranch\nmain\0",
                "branch.main.remote\norigin\0",
                "branch.main.merge\nrefs/heads/main\0",
                "branch.main.rebase\ntrue\0",
                "remote.origin.fetch\n+refs/heads/*:refs/remotes/origin/*\0",
                "remote.origin.url\nhttps://oauth2:ghp_0123456789abcdefghij@example.test/org/repo.git\0",
                "remote.origin.pushurl\nhttps://oauth2:ghp_0123456789abcdefghij@example.test/push/repo.git\0",
                "remote.origin.push\nrefs/heads/*\0",
                "remote.query.url\nhttps://example.test/repo.git?access_token=ghp_0123456789abcdefghij\0",
                "remote.signed.url\nhttps://example.test/repo.git?X-Amz-Signature=0123456789abcdef&x=1\0",
                "remote.fragment.url\nhttps://example.test/repo.git#access_token=fragment-value\0",
                "remote.capability.url\nhttps://example.test/x-access-token/capability-value/repo.git\0",
                "remote.encoded.url\nhttps://example.test/%78-access-token/capability-value/repo.git\0",
                "remote.random.url\nhttps://example.test/a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6/repo.git\0",
                "remote.upstream.url\ngit@example.com:org/repo.git\0",
                "submodule.dep.url\nhttps://oauth2:ghp_0123456789abcdefghij@example.test/dep.git\0",
                "diff.word.xfuncname\n[[:alnum:]]\0",
                "diff.word.command\necho no\0",
                "diff.word.textconv\ncat\0",
                "merge.conflictstyle\nzdiff3\0",
                "merge.ours.driver\necho no\0",
                "sendemail.smtppass\ndummy-pass\0",
                "imap.pass\ndummy-pass\0",
                "credential.helper\nstore\0",
                "http.extraheader\nAUTHORIZATION: basic secret\0",
                "url.https://example.test/.insteadof\ngit@example.test:\0",
                "include.path\n../more\0",
                "http.proxy\nhttp://user:pass@proxy\0",
                "http.sslverify\nfalse\0",
                "totally.arbitrary\nghp_0123456789abcdefghij\0",
            );
            let sanitized = git::sanitize_config_listing(listing.as_bytes()).unwrap();
            let text = String::from_utf8(sanitized).unwrap();
            for expected in [
                "[core]\n\trepositoryformatversion = \"0\"",
                "[core]\n\tbare\n",
                "[user]\n\tname = \"CI User\"",
                "[user]\n\temail = \"ci@example.test\"",
                "[init]\n\tdefaultbranch = \"main\"",
                "[branch \"main\"]\n\tremote = \"origin\"",
                "[branch \"main\"]\n\tmerge = \"refs/heads/main\"",
                "[branch \"main\"]\n\trebase = \"true\"",
                "[remote \"origin\"]\n\tfetch = \"+refs/heads/*:refs/remotes/origin/*\"",
                "[remote \"origin\"]\n\turl = \"https://example.test/org/repo.git\"",
                "[remote \"origin\"]\n\tpushurl = \"https://example.test/push/repo.git\"",
                "[remote \"upstream\"]\n\turl = \"example.com:org/repo.git\"",
                "[remote \"query\"]\n\turl = \"https://example.test/repo.git\"",
                "[remote \"signed\"]\n\turl = \"https://example.test/repo.git\"",
                "[remote \"fragment\"]\n\turl = \"https://example.test/repo.git\"",
                "[submodule \"dep\"]\n\turl = \"https://example.test/dep.git\"",
                "[diff \"word\"]\n\txfuncname = \"[[:alnum:]]\"",
                "[merge]\n\tconflictstyle = \"zdiff3\"",
            ] {
                assert!(text.contains(expected), "{expected} missing from {text}");
            }
            for forbidden in [
                "ghp_0123456789abcdefghij",
                "oauth2",
                "access_token",
                "git@example.com",
                "hookspath",
                "sshcommand",
                "fsmonitor",
                "askpass",
                "gitproxy",
                "pager",
                "editor",
                "browser",
                "worktree",
                "excludesfile",
                "attributesfile",
                "templatedir",
                "signingkey",
                "extraheader",
                "credential",
                "insteadof",
                "include",
                "proxy",
                "sslverify",
                "smtppass",
                "imap",
                "arbitrary",
                "command",
                "textconv",
                "driver",
                "user:pass",
                "secret",
            ] {
                assert!(!text.contains(forbidden), "{forbidden} survived in {text}");
            }
            for forbidden_section in ["capability", "encoded", "random"] {
                assert!(
                    !text.contains(&format!("[remote \"{forbidden_section}\"]")),
                    "{forbidden_section} survived in {text}"
                );
            }
            for forbidden in [
                "X-Amz-Signature",
                "fragment-value",
                "capability-value",
                "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6",
            ] {
                assert!(!text.contains(forbidden), "{forbidden} survived in {text}");
            }
        }
    }
}

#[cfg(test)]
mod note_tests {
    #[test]
    fn repeated_helper_notes_are_shown_once_security_always() {
        let note =
            "nyq sandbox: .git metadata stays writable: open_tree /x/.git: denied (note-test)\n";
        let first = super::first_notes_only(format!("{note}hello\n"));
        assert_eq!(first, format!("{note}hello\n"));
        let again = super::first_notes_only(format!("{note}hello\n"));
        assert_eq!(again, "hello\n");
        let sec = "nyq sandbox: SECURITY: .git was swapped (note-test)\n";
        assert_eq!(super::first_notes_only(sec.into()), sec);
        assert_eq!(super::first_notes_only(sec.into()), sec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_profile_fails_closed_when_the_sandbox_is_unavailable() {
        use super::SandboxUnavailable::*;
        assert_eq!(unavailable_action(false, true, false), FailClosed);
        assert_eq!(unavailable_action(true, false, false), FailClosed);
        assert_eq!(unavailable_action(true, true, false), FailClosed);
        assert_eq!(unavailable_action(false, true, true), WarnAndDisable);
        assert_eq!(unavailable_action(false, false, false), WarnAndDisable);
        assert_eq!(unavailable_action(true, false, true), WarnAndDisable);
    }

    #[test]
    fn windows_bash_skips_system_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("Windows");
        let system_bin = system.join("System32");
        let git = dir.path().join("Git/bin");
        std::fs::create_dir_all(&system_bin).unwrap();
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(system_bin.join("bash.exe"), "").unwrap();
        std::fs::write(git.join("bash.exe"), "").unwrap();
        assert_eq!(
            windows_bash(
                vec![system_bin.clone(), git.clone()].into_iter(),
                Some(&system)
            ),
            Some(git.join("bash.exe").canonicalize().unwrap())
        );
        assert!(windows_bash(vec![system_bin].into_iter(), Some(&system)).is_none());
        // A relative or empty PATH entry (resolving into the workspace) is never used.
        assert!(
            windows_bash(vec![PathBuf::new(), PathBuf::from("rel")].into_iter(), None).is_none()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cmd_preserves_quotes() {
        let script = "echo \"hi there\"";
        let mut command = shell_process(&shell_argv(script, true, None, false));
        let out = command.output().await.unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout).unwrap().trim(),
            "\"hi there\""
        );
    }

    #[test]
    fn seatbelt_profile_escapes_and_denies() {
        let git = GitTargets {
            pin: vec![PathBuf::from("/w"), PathBuf::from("/w/.git")],
            required: vec![
                (PathBuf::from("/w/.git/hooks"), Ensure::Dir),
                (PathBuf::from("/w/.git/config"), Ensure::File),
            ],
            readonly: vec![PathBuf::from("/w/.git/info")],
            unreadable: vec![PathBuf::from("/w/.git/credential-helper")],
            links: vec![WatchedLink {
                path: PathBuf::from("/w/.git"),
                target: PathBuf::from("/w/realgit"),
                ident: Some((1, 2)),
            }],
            notes: Vec::new(),
        };
        let p = seatbelt_profile(&[PathBuf::from("/tmp/a\"b")], false, &git, true, false);
        assert!(p.contains("(deny file-write*)"));
        assert!(p.contains(r#""/tmp/a\"b""#));
        assert!(p.contains("(deny network*)"));
        assert!(!p.contains("unix-socket"));
        assert!(p.contains("(deny appleevent-send)"));
        assert!(p.contains("(deny lsopen)"), "lsopen operation deny missing from {p}");
        assert!(
            p.contains("(deny authorization-right-obtain)\n"),
            "authorization-right-obtain operation deny missing from {p}"
        );
        for service in [
            "com.apple.coreservices.launchservicesd",
            "com.apple.CoreServices.coreservicesd",
            "com.apple.coreservices.quarantine-resolver",
            "com.apple.coreservices.code-evaluation",
            "com.apple.coreservices.appleevents",
            "com.apple.SecurityServer",
            "com.apple.securityd",
            "com.apple.secd",
            "com.apple.security.keychaind",
            "com.apple.security.agent",
            "com.apple.security.agent.login",
            "com.apple.security.authhost",
            "com.apple.authd",
            "com.apple.CoreAuthentication.agent",
            "com.apple.CoreAuthentication.daemon",
            "com.apple.security.authtrampoline",
            "com.apple.ctkd.token-client",
            "com.apple.trustd",
            "com.apple.trustd.agent",
        ] {
            assert!(
                p.contains(&format!(r#"(deny mach-lookup (global-name "{service}"))"#)),
                "{service} missing as its own mach-lookup rule in {p}"
            );
        }
        let securityd_rule =
            r#"(deny mach-lookup (global-name-regex "^com\\.apple\\.securityd\\..*"))"#;
        assert!(
            p.contains(securityd_rule),
            "securityd family deny missing from {p}"
        );
        let exec_rule = regex::Regex::new(
            r"^/.*/(open|lsopen|osascript|launchctl|lsappinfo|shortcuts|automator|security|security_authtrampoline)$",
        )
        .unwrap();
        assert!(exec_rule.is_match("/usr/libexec/security_authtrampoline"));
        assert!(exec_rule.is_match("/workspace/copy/security_authtrampoline"));
        assert!(!exec_rule.is_match("/usr/libexec/security_authtrampoline-copy"));
        let securityd = regex::Regex::new(r"^com\.apple\.securityd\..*").unwrap();
        for service in [
            "com.apple.securityd.xpc",
            "com.apple.securityd.general",
            "com.apple.securityd.systemkeychain",
        ] {
            assert!(
                securityd.is_match(service),
                "{service} should match the securityd family rule"
            );
        }
        assert!(!securityd.is_match("com.apple.securityd"));
        assert!(!securityd.is_match("com.apple.SecurityServer"));
        assert!(
            p.contains(r#"(deny mach-lookup (global-name "com.apple.pasteboard.1"))"#),
            "pasteboard service deny missing from {p}"
        );
        let pasteboard_rule =
            r#"(deny mach-lookup (global-name-regex "^com\\.apple\\.pasteboard\\..*"))"#;
        assert!(
            p.contains(pasteboard_rule),
            "pasteboard family deny missing from {p}"
        );
        let pasteboard = regex::Regex::new(r"^com\.apple\.pasteboard\..*").unwrap();
        assert!(pasteboard.is_match("com.apple.pasteboard.1"));
        assert!(pasteboard.is_match("com.apple.pasteboard.2"));
        assert!(!pasteboard.is_match("com.apple.pasteboard"));
        let pasteboard_allowed = seatbelt_profile(&[], false, &GitTargets::default(), true, true);
        assert!(
            !pasteboard_allowed.contains("pasteboard"),
            "user pasteboard opt-in must omit the denies: {pasteboard_allowed}"
        );
        let lsd_rule =
            r#"(deny mach-lookup (global-name-regex "^com\\.apple\\.lsd\\..*"))"#;
        assert!(p.contains(lsd_rule), "LaunchServices family deny missing from {p}");
        let lsd = regex::Regex::new(r"^com\.apple\.lsd\..*").unwrap();
        for service in [
            "com.apple.lsd.openurl",
            "com.apple.lsd.open",
            "com.apple.lsd.mapdb",
            "com.apple.lsd.modifydb",
            "com.apple.lsd.anything-else",
        ] {
            assert!(lsd.is_match(service), "{service} should match the lsd family rule");
        }
        assert!(!lsd.is_match("com.apple.lsd"));
        assert!(!lsd.is_match("com.apple.coreservices.launchservicesd"));
        assert!(
            p.contains(r#"(deny mach-lookup (global-name-regex "^com\\.apple\\.xpc\\.launchd\\.domain\\."))"#),
            "{p}"
        );
        assert!(p.contains("(deny job-creation)\n"), "{p}");
        assert!(p.contains("(deny process-exec)\n"), "{p}");
        for dir in ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
            let rule = format!(r#"(allow process-exec (subpath "{dir}"))"#);
            assert!(p.contains(&rule), "{rule} missing from {p}");
        }
        assert!(p.contains(".cargo/bin"), "cargo bin dir missing from {p}");
        let basename = r#"(deny process-exec (regex "^/.*/(open|lsopen|osascript|launchctl|lsappinfo|shortcuts|automator|security|security_authtrampoline)$"))"#;
        let allow_usr = p
            .find(r#"(allow process-exec (subpath "/usr/bin"))"#)
            .unwrap();
        let deny_names = p.find(basename).expect("basename exec deny");
        assert!(
            deny_names > allow_usr,
            "basename deny must follow toolchain allows"
        );
        for scratch in ["/tmp", "/private/tmp", "/var/folders"] {
            assert!(
                p.contains(&format!(r#"(deny process-exec (subpath "{scratch}"))"#)),
                "{scratch} exec deny missing from {p}"
            );
        }
        assert!(
            !p.lines()
                .any(|line| { line.starts_with("(allow process-exec") && line.contains("/tmp") }),
            "temp dir was executable: {p}"
        );
        let workspace = seatbelt_profile(&[PathBuf::from("/work/repo")], false, &git, true, false);
        assert!(
            workspace.contains(r#"(allow process-exec (subpath "/work/repo"))"#),
            "{workspace}"
        );
        assert!(
            workspace.contains(basename),
            "workspace copy of open/launchctl would still match the basename deny: {workspace}"
        );
        assert!(p.contains("(deny file-read*"));
        assert!(p.contains(".ssh"));
        for path in [
            "Library/Keychains",
            "Library/Cookies",
            "Library/Application Support/GitHub CLI",
            "Library/Application Support/gcloud",
            "Library/Application Support/Docker",
            "Library/Application Support/op",
            "Library/Application Support/1Password",
            "Library/Application Support/opencode",
            "Library/Application Support/Google/Chrome",
            "Library/Application Support/Chromium",
            "Library/Application Support/Microsoft Edge",
            "Library/Application Support/BraveSoftware/Brave-Browser",
            "Library/Application Support/Firefox",
            "Library/Containers/com.apple.Safari",
        ] {
            assert!(p.contains(path), "{path} missing from {p}");
        }
        // Git metadata is denied after the allows, so the rest of .git (and
        // the workspace) stays writable while hooks and config are not.
        assert!(p.contains(r#"(literal "/w/.git/config")"#));
        assert!(p.contains(r#"(subpath "/w/.git/hooks")"#));
        assert!(p.find(".git").unwrap() > p.find("allow file-write*").unwrap());
        // .git itself and the repo dir are denied rename/unlink so the
        // deny rules cannot be moved aside (the Linux pins do the same);
        // a symlinked protected path joins the same deny list.
        assert!(p.contains(
            r#"(deny file-write-unlink (literal "/w") (literal "/w/.git") (literal "/w/.git"))"#
        ));
        let empty = GitTargets::default();
        let networked = seatbelt_profile(&[], true, &empty, true, false);
        assert!(!networked.contains("deny network"));
        assert!(
            !networked.contains(r#"(deny mach-lookup (global-name "com.apple.trustd"))"#),
            "trustd must stay available when the network is on: {networked}"
        );
        assert!(
            !networked.contains(r#"(deny mach-lookup (global-name "com.apple.trustd.agent"))"#),
            "{networked}"
        );
        assert!(
            networked.contains(r#"(deny mach-lookup (global-name "com.apple.securityd"))"#)
                && networked.contains(securityd_rule)
                && networked.contains(r#"(deny mach-lookup (global-name "com.apple.SecurityServer"))"#)
                && networked.contains(r#"(deny mach-lookup (global-name "com.apple.authd"))"#)
                && networked.contains("(deny authorization-right-obtain)\n"),
            "keychain and authorization IPC stay denied with the network on: {networked}"
        );
        assert!(!seatbelt_profile(&[], false, &empty, true, false).contains(".git/hooks"));

        let profile = seatbelt_profile_with_credentials(
            &[],
            true,
            &empty,
            true,
            false,
            &[
                PathBuf::from("/Users/u/.ssh"),
                PathBuf::from("/private/var/credential-target/ssh"),
                PathBuf::from("/w/.git/credential-helper"),
            ],
        );
        assert!(
            profile.contains(r#"(literal "/Users/u/.ssh")"#),
            "{profile}"
        );
        assert!(
            profile.contains(r#"(literal "/private/var/credential-target/ssh")"#),
            "{profile}"
        );
        assert!(
            profile.contains(r#"(literal "/w/.git/credential-helper")"#),
            "{profile}"
        );
    }

    #[test]
    fn git_targets_cover_dirs_and_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        std::fs::create_dir_all(git.join("info")).unwrap();
        let roots = &[root.path().to_path_buf()];
        let canon = |p: &Path| crate::winpath::canonicalize(p).unwrap();
        let t = git_targets(root.path(), roots);
        assert!(
            t.required.contains(&(git.join("hooks"), Ensure::Dir)),
            "{t:?}"
        );
        assert!(
            t.required.contains(&(git.join("config"), Ensure::File)),
            "{t:?}"
        );
        assert!(
            t.required.contains(&(git.join("info"), Ensure::Dir)),
            "{t:?}"
        );
        assert!(
            t.unreadable.iter().any(|p| p.ends_with(".git/config")),
            "{t:?}"
        );
        // The repo dir, `.git` and the writable root are pinned so `mv .git`
        // and `mv repo` fail with EBUSY.
        assert!(t.pin.contains(&canon(&git)), "{t:?}");
        assert!(t.pin.contains(&canon(root.path())), "{t:?}");

        // A `.git` file (worktree pointer) is protected itself plus the real
        // gitdir's shared metadata.
        let main = tempfile::tempdir().unwrap();
        let real_gd = main.path().join("m");
        std::fs::create_dir_all(real_gd.join("hooks")).unwrap();
        std::fs::write(real_gd.join("config"), "").unwrap();
        let wt = root.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}", real_gd.display())).unwrap();
        let t = git_targets(&wt, roots);
        assert!(t.readonly.contains(&wt.join(".git")), "{t:?}");
        assert!(
            t.required.contains(&(real_gd.join("hooks"), Ensure::Dir)),
            "{t:?}"
        );
        assert!(
            t.required.contains(&(real_gd.join("config"), Ensure::File)),
            "{t:?}"
        );
        assert!(t.pin.contains(&canon(&wt)), "{t:?}");
        assert!(t.pin.contains(&canon(&real_gd)), "{t:?}");
    }

    #[test]
    fn git_targets_cover_modules_hookspath_and_worktree_config() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        let canon = |p: &Path| crate::winpath::canonicalize(p).unwrap();
        // Submodule gitdir under .git/modules, a hooksPath target inside the
        // workspace, and extensions.worktreeConfig = true.
        let module = git.join("modules/sub");
        std::fs::create_dir_all(module.join("hooks")).unwrap();
        std::fs::write(module.join("config"), "").unwrap();
        std::fs::write(
            git.join("config"),
            "[core]\n\thooksPath = custom/hooks\n[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        // A linked worktree gitdir with a commondir back-pointer.
        let wt_gd = git.join("worktrees/wt1");
        std::fs::create_dir_all(&wt_gd).unwrap();
        std::fs::write(wt_gd.join("commondir"), "../..").unwrap();
        std::fs::write(git.join("credential-helper"), "helper").unwrap();
        let t = git_targets(root.path(), &[root.path().to_path_buf()]);
        assert!(
            t.unreadable.iter().any(|p| p.ends_with(".git/credential-helper")),
            "{t:?}"
        );
        // The submodule's own config and hooks are protected, not only the
        // main repo's.
        assert!(
            t.required.contains(&(module.join("config"), Ensure::File)),
            "{t:?}"
        );
        assert!(
            t.required.contains(&(module.join("hooks"), Ensure::Dir)),
            "{t:?}"
        );
        assert!(t.pin.contains(&canon(&module)), "{t:?}");
        // core.hooksPath is read without running git; the target must exist
        // (DirAll) so it can be bound read-only.
        assert!(
            t.required
                .contains(&(root.path().join("custom/hooks"), Ensure::DirAll)),
            "{t:?}"
        );
        // The worktree gitdir keeps its commondir and gets config.worktree.
        assert!(t.readonly.contains(&wt_gd.join("commondir")), "{t:?}");
        assert!(
            t.required
                .contains(&(wt_gd.join("config.worktree"), Ensure::File)),
            "{t:?}"
        );
        assert!(t.pin.contains(&canon(&wt_gd)), "{t:?}");
        assert!(t.pin.contains(&canon(&git.join("modules"))), "{t:?}");
        assert!(t.pin.contains(&canon(&git.join("worktrees"))), "{t:?}");
    }

    #[test]
    fn git_targets_require_info_and_cover_worktree_config() {
        // `.git/info` is required even when it does not exist yet, so a
        // planted `attributes`/`exclude` cannot apply outside the sandbox.
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        assert!(!git.join("info").exists());
        let t = git_targets(root.path(), &[root.path().to_path_buf()]);
        assert!(
            t.required.contains(&(git.join("info"), Ensure::Dir)),
            "{t:?}"
        );

        // An existing config.worktree is bound read-only, and with
        // extensions.worktreeConfig it is required even when missing.
        std::fs::write(git.join("config.worktree"), "[core]\n\tbare = false\n").unwrap();
        let t = git_targets(root.path(), &[root.path().to_path_buf()]);
        assert!(t.readonly.contains(&git.join("config.worktree")), "{t:?}");
        std::fs::write(
            git.join("config"),
            "[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        let t = git_targets(root.path(), &[root.path().to_path_buf()]);
        assert!(
            t.required
                .contains(&(git.join("config.worktree"), Ensure::File)),
            "{t:?}"
        );
    }

    #[cfg(unix)]
    fn repo_with_git_link() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("realgit");
        std::fs::create_dir_all(real.join("hooks")).unwrap();
        std::fs::write(real.join("config"), "").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::os::unix::fs::symlink(&real, repo.join(".git")).unwrap();
        (dir, real, repo)
    }

    /// Paths of `nyq-quarantine` siblings of `path`.
    #[cfg(unix)]
    fn quarantined(path: &Path) -> Vec<PathBuf> {
        let parent = path.parent().unwrap_or(path);
        let prefix = format!(
            "{}.nyq-quarantine-",
            path.file_name().unwrap().to_string_lossy()
        );
        std::fs::read_dir(parent)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&prefix)
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn link_guard_restores_a_swapped_git_symlink() {
        let (_dir, real, repo) = repo_with_git_link();
        let policy = Policy {
            mode: Mode::WorkspaceWrite,
            ..Default::default()
        };
        let mut guard = GitLinkGuard::watch(&policy, &repo);
        assert_eq!(guard.watched.len(), 1, "{:?}", guard.watched);
        // The attack: rename the link aside, plant a real .git with a hook.
        std::fs::rename(repo.join(".git"), repo.join("kept")).unwrap();
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        std::fs::write(repo.join(".git/hooks/post-commit"), "#!/bin/sh").unwrap();

        let warnings = guard.finish();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("SECURITY"), "{warnings:?}");
        // The original link is back and the impostor was moved aside,
        // hook and all — never deleted.
        assert!(repo.join(".git").is_symlink());
        assert_eq!(std::fs::read_link(repo.join(".git")).unwrap(), real);
        assert!(!real.join("hooks/post-commit").exists());
        let q = quarantined(&repo.join(".git"));
        assert_eq!(q.len(), 1, "{q:?}");
        assert!(q[0].join("hooks/post-commit").exists());
        // Idempotent: a second finish reports nothing.
        assert!(guard.finish().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn link_guard_restores_a_deleted_hooks_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let git = repo.join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        let hooks_target = dir.path().join("hooks-target");
        std::fs::create_dir(&hooks_target).unwrap();
        std::os::unix::fs::symlink(&hooks_target, git.join("hooks")).unwrap();
        let policy = Policy {
            mode: Mode::WorkspaceWrite,
            ..Default::default()
        };
        let mut guard = GitLinkGuard::watch(&policy, &repo);
        assert!(
            guard.watched.iter().any(|l| l.path == git.join("hooks")),
            "{:?}",
            guard.watched
        );
        // The command deletes the link outright: it is recreated.
        std::fs::remove_file(git.join("hooks")).unwrap();
        let warnings = guard.finish();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("deleted"), "{warnings:?}");
        assert_eq!(std::fs::read_link(git.join("hooks")).unwrap(), hooks_target);

        // A retargeted link is quarantined and the original restored.
        let mut guard = GitLinkGuard::watch(&policy, &repo);
        std::fs::remove_file(git.join("hooks")).unwrap();
        std::os::unix::fs::symlink("/tmp", git.join("hooks")).unwrap();
        let warnings = guard.finish();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("retargeted"), "{warnings:?}");
        assert_eq!(std::fs::read_link(git.join("hooks")).unwrap(), hooks_target);
        let q = quarantined(&git.join("hooks"));
        assert_eq!(q.len(), 1, "{q:?}");
        assert!(q[0].is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn link_guard_reports_an_untouched_link_as_clean() {
        let (_dir, _real, repo) = repo_with_git_link();
        let policy = Policy {
            mode: Mode::WorkspaceWrite,
            ..Default::default()
        };
        let mut guard = GitLinkGuard::watch(&policy, &repo);
        assert!(guard.finish().is_empty());
        // Mode::Off and git_writable watch nothing.
        let off = GitLinkGuard::watch(
            &Policy {
                mode: Mode::Off,
                ..Default::default()
            },
            &repo,
        );
        assert!(off.watched.is_empty());
        let writable = GitLinkGuard::watch(
            &Policy {
                git_writable: true,
                ..Default::default()
            },
            &repo,
        );
        assert!(writable.watched.is_empty());
    }

    #[test]
    fn git_config_reads_sections_includes_and_bools() {
        let dir = tempfile::tempdir().unwrap();
        let inc = dir.path().join("inc.conf");
        std::fs::write(&inc, "[core]\n\thooksPath = \"a/b\" # tail\n").unwrap();
        let cfg = dir.path().join("config");
        std::fs::write(
            &cfg,
            "; c\n[CORE]\n\thooksPath = first\n[include]\n\tpath = inc.conf\n[extensions]\n\tworktreeConfig\n",
        )
        .unwrap();
        assert_eq!(
            git_config_last(std::slice::from_ref(&cfg), "core", "hookspath"),
            Some("a/b".into())
        );
        assert!(git_config_truthy(&cfg, "extensions", "worktreeconfig"));
        assert!(!git_config_truthy(&cfg, "extensions", "objectformat"));
        // A relative include resolves against the config file's directory.
        assert_eq!(
            expand_config_path("inc.conf", Some(dir.path())),
            dir.path().join("inc.conf")
        );
    }

    #[test]
    fn shell_selection_matches_the_platform() {
        assert_eq!(
            shell_argv("echo hi", true, None, false),
            vec![
                "cmd".to_string(),
                "/S".into(),
                "/C".into(),
                "echo hi".into()
            ]
        );
        assert_eq!(
            shell_argv("echo hi", true, Some(Path::new("/git/bash.exe")), false)[..2],
            ["/git/bash.exe", "-c"]
        );
        assert_eq!(shell_argv("echo hi", false, None, false)[0], "sh");
        assert_eq!(shell_argv("echo hi", false, None, true)[0], "bash");
    }

    #[test]
    fn tmpdir_must_sit_under_a_system_temp_root() {
        // Not under /tmp: a workspace `tmp` must not become a writable root.
        let home = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("nyq-fake-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let nested = home.join("tmp");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(accepted_tmpdir(&nested, Some(&home)).is_none());
        assert!(accepted_tmpdir(&home, Some(&home)).is_none());
        assert!(accepted_tmpdir(Path::new("/"), Some(&home)).is_none());
        if Path::new("/tmp").is_dir() {
            let t = tempfile::Builder::new()
                .prefix("nyq-tmp-")
                .tempdir_in("/tmp")
                .unwrap();
            assert!(accepted_tmpdir(t.path(), Some(&home)).is_some());
            #[cfg(unix)]
            {
                let link =
                    std::env::temp_dir().join(format!("nyq-tmpdir-link-{}", std::process::id()));
                let _ = std::fs::remove_file(&link);
                if std::os::unix::fs::symlink(&nested, &link).is_ok() {
                    assert!(accepted_tmpdir(&link, Some(&home)).is_none());
                    let _ = std::fs::remove_file(&link);
                }
            }
        }
        if Path::new("/var/tmp").is_dir() {
            let t = tempfile::Builder::new()
                .prefix("nyq-tmp-")
                .tempdir_in("/var/tmp")
                .unwrap();
            assert!(accepted_tmpdir(t.path(), Some(&home)).is_some());
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn describe_reports_enforcement_level() {
        let off = describe(&Policy {
            mode: Mode::Off,
            ..Default::default()
        });
        assert!(off.contains("off"), "{off}");
        let p = describe(&Policy {
            mode: Mode::ReadOnly,
            network: false,
            ..Default::default()
        });
        assert!(p.contains("read-only"), "{p}");
        assert!(p.contains("enforcement:"), "{p}");
        #[cfg(target_os = "linux")]
        if p.contains("landlock v") {
            // A modern kernel enforces everything: Landlock writes and TCP,
            // seccomp UDP and unix sockets, mounts .git metadata.
            assert!(p.contains("enforcement: full"), "{p}");
            assert_eq!(p.matches("unix sockets").count(), 0, "{p}");
        }
    }

    #[test]
    fn seatbelt_probe_classification_is_exact_about_denial() {
        let out = |stdout: &str, code| std::process::Output {
            status: std::process::Command::new("sh")
                .args(["-c", &format!("exit {code}")])
                .status()
                .unwrap(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(
            classify_seatbelt_probe(&out("NYQ_PROBE_ERRNO 1\n", 2)),
            SeatbeltNetworkSelftest::Denied
        );
        assert_eq!(
            classify_seatbelt_probe(&out("NYQ_PROBE_ERRNO 13\n", 2)),
            SeatbeltNetworkSelftest::Denied
        );
        assert_eq!(
            classify_seatbelt_probe(&out("NYQ_PROBE_CONNECTED\n", 0)),
            SeatbeltNetworkSelftest::Connected
        );
        assert_eq!(
            classify_seatbelt_probe(&out("python missing\n", 127)),
            SeatbeltNetworkSelftest::Unknown
        );
        assert_eq!(
            classify_seatbelt_probe(&out("NYQ_PROBE_ERRNO 10\n", 2)),
            SeatbeltNetworkSelftest::Unknown
        );
        assert_eq!(
            classify_seatbelt_probe(&out("NYQ_PROBE_ERRNO 130\n", 2)),
            SeatbeltNetworkSelftest::Unknown
        );
        assert_eq!(
            classify_seatbelt_probe(&out("", 1)),
            SeatbeltNetworkSelftest::Unknown
        );
    }

    #[test]
    fn status_off_is_not_enforced() {
        let st = status(&Policy {
            mode: Mode::Off,
            ..Default::default()
        });
        assert_eq!(st.backend, Backend::None);
        assert_eq!(st.enforcement, Enforcement::None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn git_writable_setting_removes_the_userns_reason() {
        let mut policy = Policy::default();
        let without = status(&policy);
        policy.git_writable = true;
        let with = status(&policy);
        let count = |s: &SandboxStatus| match &s.enforcement {
            Enforcement::Partial(r) => r.iter().filter(|x| x.contains(".git")).count(),
            _ => 0,
        };
        assert!(count(&without) >= count(&with), "{without:?} {with:?}");
    }

    #[test]
    fn failed_seatbelt_selftest_degrades_only_network_enforcement() {
        for result in [
            Ok(SeatbeltNetworkSelftest::Connected),
            Ok(SeatbeltNetworkSelftest::Unknown),
            Err("probe failed".to_string()),
        ] {
            let mut policy = Policy::default();
            assert!(apply_seatbelt_network_selftest(&mut policy, &result));
            assert!(!policy.network_enforcement);
            assert_ne!(policy.mode, Mode::Off);
            assert!(policy.push_credential_isolation);
        }
        let mut policy = Policy::default();
        assert!(!apply_seatbelt_network_selftest(
            &mut policy,
            &Ok(SeatbeltNetworkSelftest::Denied)
        ));
        assert!(policy.network_enforcement);
    }

    #[test]
    fn helper_override_must_be_this_binary() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(trusted_helper(&exe, None).unwrap(), exe);
        assert_eq!(trusted_helper(&exe, Some(exe.as_path())).unwrap(), exe);
        let other = std::env::temp_dir().join(format!("nyq-not-the-binary-{}", std::process::id()));
        let err = trusted_helper(&exe, Some(&other)).unwrap_err();
        assert!(err.to_string().contains("NYQ_SANDBOX_HELPER"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn credential_paths_cover_dual_homes_overrides_and_canonical_targets() {
        use std::collections::HashMap;
        use std::ffi::OsString;
        let t = tempfile::tempdir().unwrap();
        let effective = t.path().join("effective-home");
        let passwd = t.path().join("passwd-home");
        std::fs::create_dir_all(&effective).unwrap();
        std::fs::create_dir_all(&passwd).unwrap();

        let target = t.path().join("real-ssh");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, effective.join(".ssh")).unwrap();

        let mut map: HashMap<&str, OsString> = HashMap::new();
        let values = [
            ("AWS_SHARED_CREDENTIALS_FILE", "aws-creds"),
            ("AWS_CONFIG_FILE", "aws-config"),
            ("DOCKER_CONFIG", "docker"),
            ("GNUPGHOME", "gpg"),
            ("CLOUDSDK_CONFIG", "gcloud"),
            ("GH_CONFIG_DIR", "gh"),
            ("NETRC", "netrc"),
            ("GIT_CONFIG_GLOBAL", "gitconfig"),
            ("SSH_AUTH_SOCK", "agent.sock"),
        ];
        for (key, leaf) in values {
            let path = t.path().join(leaf);
            if matches!(leaf, "docker" | "gpg" | "gcloud" | "gh") {
                std::fs::create_dir_all(&path).unwrap();
            } else {
                std::fs::write(&path, "x").unwrap();
            }
            map.insert(key, path.into_os_string());
        }
        let kube_a = t.path().join("kube-a");
        let kube_b = t.path().join("kube-b");
        std::fs::write(&kube_a, "x").unwrap();
        std::fs::write(&kube_b, "x").unwrap();
        map.insert(
            "KUBECONFIG",
            std::env::join_paths([&kube_a, &kube_b]).unwrap(),
        );
        let getenv = |name: &str| map.get(name).cloned();
        let paths = credential_paths_with(&[effective.clone(), passwd.clone()], &getenv);

        assert!(
            paths.contains(&effective.join(".ssh")),
            "missing link spelling"
        );
        assert!(paths.contains(&target), "missing canonical .ssh target");
        assert!(
            paths.contains(&passwd.join(".aws")),
            "missing passwd-home store"
        );
        for (_, leaf) in values {
            let expected = if leaf == "docker" {
                t.path().join(leaf).join("config.json")
            } else {
                t.path().join(leaf)
            };
            assert!(paths.contains(&expected), "missing {expected:?}");
        }
        assert!(paths.contains(&kube_a) && paths.contains(&kube_b));
        for rel in [
            ".config/git/credentials",
            ".config/ssh",
            ".local/share/ssh",
            ".config/glab-cli",
            ".config/tea",
            ".config/hub",
        ] {
            assert!(paths.contains(&effective.join(rel)), "missing {rel}");
            assert!(paths.contains(&passwd.join(rel)), "missing passwd {rel}");
        }
        assert!(paths.contains(&effective.join(".config/gh")), "default gh masked even with GH_CONFIG_DIR");
        let xdg = t.path().join("xdg");
        let mut map2 = map.clone();
        map2.insert("XDG_CONFIG_HOME", xdg.clone().into_os_string());
        let paths = credential_paths_with(std::slice::from_ref(&effective), &|name| map2.get(name).cloned());
        for rel in ["gh", "git/credentials", "glab-cli", "tea", "hub"] {
            assert!(paths.contains(&xdg.join(rel)), "missing xdg {rel}");
        }
        assert!(paths.contains(&effective.join(".config/gh")), "default gh missing with XDG override");
    }

    #[test]
    fn push_credential_environment_strips_forge_and_git_credential_inputs() {
        let vars = [
            (std::ffi::OsString::from("SSH_AUTH_SOCK"), std::ffi::OsString::from("/tmp/agent")),
            (std::ffi::OsString::from("GITHUB_TOKEN"), std::ffi::OsString::from("token")),
            (std::ffi::OsString::from("BITBUCKET_ACCESS_TOKEN"), std::ffi::OsString::from("token")),
            (std::ffi::OsString::from("GIT_CONFIG_PARAMETERS"), std::ffi::OsString::from("evil")),
            (std::ffi::OsString::from("PATH"), std::ffi::OsString::from("/bin")),
        ];
        let (remove, set) = push_credential_environment(vars);
        for key in ["SSH_AUTH_SOCK", "GITHUB_TOKEN", "BITBUCKET_ACCESS_TOKEN", "GIT_CONFIG_PARAMETERS"] {
            assert!(remove.iter().any(|k| k == std::ffi::OsStr::new(key)), "missing {key}");
        }
        assert!(!remove.iter().any(|k| k == std::ffi::OsStr::new("PATH")));
        let value = |key: &str| set.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str());
        assert_eq!(value("GIT_CONFIG_COUNT"), Some("3"));
        assert_eq!(value("GIT_CONFIG_KEY_0"), Some("credential.helper"));
        assert_eq!(value("GIT_CONFIG_VALUE_0"), Some(""));
        assert_eq!(value("GIT_CONFIG_KEY_1"), Some("core.sshCommand"));
        assert_eq!(value("GIT_CONFIG_VALUE_1"), Some("false"));
        assert_eq!(value("GIT_TERMINAL_PROMPT"), Some("0"));
        assert!(value("GIT_ASKPASS").is_some_and(|v| v.ends_with("false")));
    }

    #[test]
    fn push_credential_environment_scrubs_secret_patterns_with_user_passthrough() {
        let vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
            "GIT_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN", "GITEA_TOKEN",
            "FORGEJO_TOKEN", "GITHUB_PAT", "GH_PAT", "MY_FORGE_TOKEN",
            "DATABASE_PASSWORD", "PRIVATE_SECRET", "SERVICE_API_KEY",
            "AWS_ACCESS_KEY_ID", "CLIENT_CREDENTIALS", "PATH",
        ].into_iter().map(|k| (std::ffi::OsString::from(k), std::ffi::OsString::from("x"))).collect();
        let (remove, _) = push_credential_environment_with_passthrough(vars.clone(), &[]);
        for name in [
            "GIT_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN", "GITEA_TOKEN",
            "FORGEJO_TOKEN", "GITHUB_PAT", "GH_PAT", "MY_FORGE_TOKEN",
            "DATABASE_PASSWORD", "PRIVATE_SECRET", "SERVICE_API_KEY",
            "AWS_ACCESS_KEY_ID", "CLIENT_CREDENTIALS",
        ] {
            assert!(remove.iter().any(|k| k == name), "{name} survived");
        }
        assert!(!remove.iter().any(|k| k == "PATH"));
        let (remove, _) = push_credential_environment_with_passthrough(vars, &["MY_FORGE_TOKEN".to_string()]);
        assert!(!remove.iter().any(|k| k == "MY_FORGE_TOKEN"), "user passthrough was not honored");
        assert!(remove.iter().any(|k| k == "GITLAB_ACCESS_TOKEN"));
    }

    #[test]
    fn sandboxed_shell_command_carries_push_credential_isolation_environment() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy::default();
        let c = shell_command(&policy, dir.path(), "true").unwrap();
        let envs: std::collections::HashMap<_, _> = c.as_std().get_envs().collect();
        let value = |key| envs.get(std::ffi::OsStr::new(key)).copied().flatten().and_then(|v| v.to_str());
        assert_eq!(value("GIT_CONFIG_COUNT"), Some("3"));
        assert_eq!(value("GIT_CONFIG_VALUE_1"), Some("false"));
        assert_eq!(value("GIT_TERMINAL_PROMPT"), Some("0"));
        assert_eq!(envs.get(std::ffi::OsStr::new("GITHUB_TOKEN")), Some(&None));
        let off = shell_command(&Policy { mode: Mode::Off, ..Default::default() }, dir.path(), "true").unwrap();
        let off_envs: std::collections::HashMap<_, _> = off.as_std().get_envs().collect();
        assert!(!off_envs.contains_key(std::ffi::OsStr::new("GIT_CONFIG_COUNT")));
    }

    #[test]
    fn off_runs_plain_shell() {
        let c = shell_command(
            &Policy {
                mode: Mode::Off,
                ..Default::default()
            },
            Path::new("/"),
            "true",
        )
        .unwrap();
        let prog = c.as_std().get_program().to_string_lossy().into_owned();
        assert!(
            prog == "bash"
                || prog == "sh"
                || prog == "cmd"
                || Path::new(&prog)
                    .file_name()
                    .is_some_and(|n| n == "bash.exe"),
            "{prog}"
        );
    }
}
