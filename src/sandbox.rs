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
//! - a seccomp filter that fails `socket()` with EACCES for AF_UNIX, whatever
//!   the network policy (`NYQ_SANDBOX_UNIX=1` re-allows it), and, when the
//!   network policy is off, for AF_INET/AF_INET6 of any type (covering UDP).
//!   It also fails `io_uring_setup`/`io_uring_enter`/`io_uring_register` with
//!   EPERM so IORING_OP_SOCKET cannot bypass the family check.
//!
//! macOS wraps the shell in `sandbox-exec` with an equivalent Seatbelt
//! profile, including deny rules for the same `.git` paths; the link-swap
//! check runs in the outer process after `sandbox-exec` exits. Other platforms
//! have no sandbox; `check` reports that. `NYQ_SANDBOX_GIT_WRITABLE=1` opts
//! out of git-metadata protection on both, `NYQ_SANDBOX_GIT_STRICT=1`
//! refuses to run when that protection cannot be applied (the default is a
//! warning and `partial` enforcement status). In the non-strict fallback the
//! helper applies every mount the kernel accepts, reports precisely which pin
//! or read-only bind failed, and the outer process strips that static report
//! from model-visible tool output after surfacing it once on user stderr:
//! failed pins lose rename protection and failed read-only paths stay
//! writable, while accepted mounts and the post-command link check remain in
//! force.
#![cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]

use std::path::{Path, PathBuf};

pub(crate) mod cache;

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

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::ReadOnly => "read-only",
            Mode::WorkspaceWrite => "workspace-write",
        }
    }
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
    /// Permit AF_UNIX sockets, which reach host daemons such as an SSH agent
    /// or Docker. Denied even when `network` is allowed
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
    /// Treat repository-local git config and helper files as credential
    /// stores too. The CI profile sets this because CI checkout actions often
    /// persist tokens in `.git/config`.
    pub hide_git_credentials: bool,
    /// Let sandboxed macOS commands use the pasteboard. This is controlled by
    /// the user-level `macos_allow_pasteboard` setting and defaults to false.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub macos_allow_pasteboard: bool,
    /// Use the real global toolchain caches instead of per-workspace private
    /// ones. Controlled by the user-only `sandbox_shared_caches` setting.
    pub shared_caches: bool,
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
            hide_git_credentials: false,
            macos_allow_pasteboard: false,
            shared_caches: false,
            writable: Vec::new(),
        }
    }
}

/// Helper notes already shown to the model of each conversation.
static SHOWN_NOTES: crate::instance::PerInstance<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = crate::instance::PerInstance::new(Default::default);

/// Notes already printed for the user in this process.
static PRINTED_NOTES: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The sandbox helper prints its notes on every command. Keep each distinct
/// operational note the first time only; `SECURITY` warnings always stay.
/// `.git metadata stays writable` is different: it is a static degradation
/// report, not command output. The outer process reports it once on stderr
/// and the model never pays for it in tool results.
pub fn first_notes_only(text: String) -> String {
    if !text.contains("nyq sandbox: ") {
        return text;
    }
    let mut shown = SHOWN_NOTES.get().lock().unwrap_or_else(|e| e.into_inner());
    text.split_inclusive('\n')
        .filter(|line| {
            let l = line.trim_end();
            if l.starts_with("nyq sandbox: .git metadata stays writable:") {
                return false;
            }
            !l.starts_with("nyq sandbox: ") || l.contains("SECURITY") || shown.insert(l.to_string())
        })
        .collect()
}

fn rustc_wrapper_is_sccache() -> bool {
    let Some(wrapper) = std::env::var_os("RUSTC_WRAPPER") else {
        return false;
    };
    let text = wrapper.to_string_lossy();
    let program = text.split_whitespace().next().unwrap_or("");
    Path::new(program)
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("sccache"))
}

/// Print an operational sandbox note once per process. These notes explain a
/// deliberate compatibility fallback; they are not command output.
fn print_note_once(line: &str) {
    let mut shown = PRINTED_NOTES.lock().unwrap_or_else(|e| e.into_inner());
    if shown.insert(line.to_string()) {
        eprintln!("{line}");
    }
}

/// The private per-workspace toolchain cache could not be created: say so once
/// and run without it (global caches stay read-only).
fn warn_cache_unavailable(root: &Path, err: &std::io::Error) {
    print_note_once(&format!(
        "nyq: sandbox toolchain cache unavailable ({}: {err}); commands run without it, and writes to shared caches stay blocked",
        root.display()
    ));
}

/// First argument of the hidden re-exec helper: `nyq __sandbox ...`.
pub const HELPER_ARG: &str = "__sandbox";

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

/// Variables that locate a credential store but whose names the environment
/// scrub drops. Like the redirected cache homes, their values are carried to
/// the Linux helper as `NYQ_SANDBOX_SOURCE_<name>` so the store stays masked.
const SCRUBBED_STORE_VARS: [&str; 3] = [
    "AWS_SHARED_CREDENTIALS_FILE",
    "GIT_CONFIG_GLOBAL",
    "SSH_AUTH_SOCK",
];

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

fn env_path(
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    names: &[&str],
) -> Option<PathBuf> {
    names
        .iter()
        .find_map(|name| getenv(name).filter(|v| !v.is_empty()).map(PathBuf::from))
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
            ".config/gh",
            ".config/glab-cli",
            ".config/tea",
            ".config/hub",
            ".config/ssh",
            ".local/share/ssh",
            ".1password/agent.sock",
            ".config/1password/agent.sock",
            ".cargo/credentials",
            ".cargo/credentials.toml",
            ".npmrc",
            ".pypirc",
            ".gradle/gradle.properties",
            ".m2/settings.xml",
            ".m2/settings-security.xml",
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
            // SSH agent sockets of 1Password and Secretive.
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
    // An override does not make the default location (above) readable: a store
    // from before the override may still be there.
    for name in [
        "GH_CONFIG_DIR",
        "GLAB_CONFIG_DIR",
        "TEA_CONFIG_DIR",
        "HUB_CONFIG",
    ] {
        if let Some(p) = env(name) {
            push(p);
        }
    }
    if let Some(xdg) = env("XDG_CONFIG_HOME") {
        for rel in ["gh", "git/credentials", "glab-cli", "tea", "hub"] {
            push(xdg.join(rel));
        }
    }
    if let Some(p) = env("NETRC") {
        push(p);
    }
    // The Linux helper starts after the outer process has redirected
    // CARGO_HOME to the private cache. The original path is carried in this
    // internal variable so a custom credential store is still masked.
    if let Some(p) = env_path(getenv, &["NYQ_SANDBOX_SOURCE_CARGO_HOME", "CARGO_HOME"]) {
        push(p.join("credentials"));
        push(p.join("credentials.toml"));
    }
    if let Some(p) = env_path(
        getenv,
        &["NYQ_SANDBOX_SOURCE_GRADLE_USER_HOME", "GRADLE_USER_HOME"],
    ) {
        push(p.join("gradle.properties"));
    }
    if let Some(p) = env_path(getenv, &["npm_config_userconfig", "NPM_CONFIG_USERCONFIG"]) {
        push(p);
    }
    if let Some(p) = env_path(getenv, &["PIP_CONFIG_FILE"]) {
        push(p);
    }
    if let Some(p) = env("GIT_CONFIG_GLOBAL") {
        push(p);
    }
    if let Some(p) = env("SSH_AUTH_SOCK") {
        push(p);
    }
    for name in SCRUBBED_STORE_VARS {
        if let Some(p) = env(&format!("NYQ_SANDBOX_SOURCE_{name}")) {
            push(p);
        }
    }
    // Sockets of the desktop's credential services. The Linux socket filter
    // closes them too; this still holds when Unix sockets are allowed.
    #[cfg(target_os = "linux")]
    {
        // SAFETY: geteuid cannot fail.
        let uid = unsafe { libc::geteuid() };
        let runtime =
            env("XDG_RUNTIME_DIR").unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
        for rel in ["gnupg", "keyring", "bus"] {
            push(runtime.join(rel));
        }
    }
    if let Some(address) = getenv("DBUS_SESSION_BUS_ADDRESS").and_then(|v| v.into_string().ok()) {
        // `unix:path=/run/user/1000/bus,guid=…;…`
        for path in address
            .split(';')
            .filter_map(|bus| bus.strip_prefix("unix:"))
            .flat_map(|bus| bus.split(','))
            .filter_map(|pair| pair.strip_prefix("path="))
        {
            push(PathBuf::from(path));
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

/// A shell command running `script` in `cwd`, confined according to the policy.
pub fn shell_command(
    policy: &Policy,
    cwd: &Path,
    script: &str,
) -> anyhow::Result<tokio::process::Command> {
    // CI's repo-credential boundary is part of the profile, not an opt-in a
    // caller may accidentally drop while constructing a policy by hand.
    let effective;
    let policy = if crate::profiles::is_ci() && !policy.hide_git_credentials {
        effective = Policy {
            hide_git_credentials: true,
            ..policy.clone()
        };
        &effective
    } else {
        policy
    };
    // Workspace-write commands use a per-workspace cache root. It is added
    // only to this process policy (not the session policy), so file tools do
    // not treat caches as workspace inputs.
    let mut adjusted = policy.clone();
    let mut cache_plan = None;
    if adjusted.mode == Mode::WorkspaceWrite {
        if adjusted.shared_caches {
            for root in cache::shared_roots() {
                // The opt-in is explicit, so make first-use package-manager
                // caches available to Landlock as well as to Seatbelt. Errors
                // are ignored here: an uncreated cache simply remains closed.
                let _ = std::fs::create_dir_all(&root);
                adjusted.writable.push(root);
            }
            for file in cache::shared_files() {
                if let Some(parent) = file.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if !file.exists() {
                    let _ = std::fs::write(&file, []);
                }
                adjusted.writable.push(file);
            }
        } else if let Some(plan) = cache::plan(&adjusted, cwd) {
            // A read-only or missing home (containers, CI images) must not
            // break every sandboxed command: without the private cache the
            // command runs as before, with global caches unwritable.
            match plan.prepare(cwd, script) {
                Ok(in_use) => {
                    adjusted.writable.push(plan.root.clone());
                    cache_plan = Some((plan, in_use));
                }
                Err(e) => warn_cache_unavailable(&plan.root, &e),
            }
        }
    }
    let policy = &adjusted;
    let argv = shell(script);
    let argv = match policy.mode {
        Mode::Off => argv,
        _ => wrap(policy, cwd, argv)?,
    };
    let mut c = shell_process(&argv);
    c.current_dir(cwd);
    if let Some(colors) = crate::ui::theme::colorfgbg() {
        c.env("COLORFGBG", colors);
    }
    // The helper process and the shell it spawns both inherit the scrubbed set.
    if policy.mode != Mode::Off {
        crate::envscrub::apply_sandbox(&mut c, &crate::envscrub::sandbox_passthrough());
        for name in SCRUBBED_STORE_VARS {
            if let Some(path) = std::env::var_os(name) {
                c.env(format!("NYQ_SANDBOX_SOURCE_{name}"), path);
            }
        }
    } else if crate::envscrub::enabled() {
        crate::envscrub::apply(&mut c, &crate::envscrub::passthrough());
    }
    if let Some((plan, in_use)) = cache_plan {
        // The command and its children inherit the lock that keeps their
        // caches from being pruned.
        #[cfg(unix)]
        // SAFETY: `fcntl` is async-signal-safe.
        unsafe {
            use std::os::unix::io::AsRawFd;
            c.pre_exec(move || {
                if libc::fcntl(in_use.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        #[cfg(not(unix))]
        let () = in_use;
        // Cache redirection is part of the sandbox policy, not inheritable
        // user state: apply it after CI environment scrubbing as well. Keep
        // the original Cargo home visible to the Linux helper's credential
        // mask calculation: CARGO_HOME itself now names the private cache.
        if let Some(source) = std::env::var_os("CARGO_HOME") {
            c.env("NYQ_SANDBOX_SOURCE_CARGO_HOME", source);
        }
        if let Some(source) = std::env::var_os("GRADLE_USER_HOME") {
            c.env("NYQ_SANDBOX_SOURCE_GRADLE_USER_HOME", source);
        }
        c.envs(plan.env);
    }
    // sccache's client talks to its local daemon over loopback TCP and starts
    // it through a Unix socket. Without either, keeping the wrapper would make
    // every rustc invocation fail even with SCCACHE_DIR redirected.
    let sccache_ipc = policy.network && (policy.unix_sockets || !cfg!(target_os = "linux"));
    if policy.mode != Mode::Off && !sccache_ipc && rustc_wrapper_is_sccache() {
        c.env_remove("RUSTC_WRAPPER");
        print_note_once(
            "nyq sandbox: disabled RUSTC_WRAPPER=sccache for this command because the sccache daemon needs loopback networking and Unix sockets; compilation continues without it (use --allow-network to keep it, on Linux with NYQ_SANDBOX_UNIX=1)",
        );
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

/// `NYQ_SANDBOX_HELPER` may name this same binary (a path alias). Any other
/// path is refused so a helper cannot skip Landlock and run the command raw.
#[cfg(any(target_os = "linux", test))]
fn trusted_helper(current: &Path, override_path: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(over) = override_path {
        let current_real =
            crate::winpath::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
        let over_real = crate::winpath::canonicalize(over).unwrap_or_else(|_| over.to_path_buf());
        if current_real != over_real {
            anyhow::bail!(
                "NYQ_SANDBOX_HELPER ({}) is not this nyq binary",
                over.display()
            );
        }
    }
    Ok(current.to_path_buf())
}

/// The nyq executable commands are confined with when nyq runs inside another
/// program: re-executing that program would just start it again.
#[cfg(target_os = "linux")]
static EMBEDDED_HELPER: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Use `path`, or `nyq` on PATH, as the sandbox helper. An error, never an
/// unconfined fallback, when it is missing or another version (the helper's
/// arguments are not a stable interface).
#[cfg(target_os = "linux")]
pub fn set_embedded_helper(
    path: Option<PathBuf>,
    cwd: &Path,
    add_dirs: &[PathBuf],
) -> anyhow::Result<()> {
    let path = embedded_helper(path, cwd, add_dirs)?;
    *EMBEDDED_HELPER.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
    Ok(())
}

/// The checked helper [`set_embedded_helper`] would use.
#[cfg(target_os = "linux")]
pub fn embedded_helper(
    path: Option<PathBuf>,
    cwd: &Path,
    add_dirs: &[PathBuf],
) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    const FIX: &str =
        "install the matching nyq, set helperPath to it, or set sandbox to \"off\" to run commands unconfined";
    let path = match path {
        Some(p) => p,
        None => std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("nyq"))
            .find(|p| p.is_file())
            .with_context(|| {
                format!("the sandbox needs the nyq executable, which is not on PATH: {FIX}")
            })?,
    };
    let path = std::fs::canonicalize(&path)
        .with_context(|| format!("sandbox helper {}", path.display()))?;
    // Before running it: a project must not be able to supply its own jailer.
    let policy = Policy {
        writable: add_dirs.to_vec(),
        ..Policy::default()
    };
    check_embedded_helper(&path, &writable_roots(&policy, cwd))?;
    let version = helper_version(&path)
        .with_context(|| format!("running the sandbox helper {}", path.display()))?;
    let want = concat!("nyq ", env!("CARGO_PKG_VERSION"));
    anyhow::ensure!(
        version == want,
        "the sandbox helper {} is `{version}`, but this library is `{want}`: {FIX}",
        path.display()
    );
    Ok(path)
}

/// Refuse a helper that the commands it confines, or another user, could
/// replace.
#[cfg(target_os = "linux")]
fn check_embedded_helper(path: &Path, writable: &[PathBuf]) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    for root in writable {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        anyhow::ensure!(
            !path.starts_with(&root),
            "the sandbox helper {} is inside {}, which commands can write: install nyq elsewhere and set helperPath to it",
            path.display(),
            root.display()
        );
    }
    let meta = std::fs::metadata(path)?;
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };
    anyhow::ensure!(
        (meta.uid() == me || meta.uid() == 0) && meta.mode() & 0o002 == 0,
        "the sandbox helper {} can be changed by another user",
        path.display()
    );
    Ok(())
}

/// What `path --version` prints, waiting at most ten seconds.
#[cfg(target_os = "linux")]
fn helper_version(path: &Path) -> anyhow::Result<String> {
    use std::io::Read;
    let mut child = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait()?.is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("it did not answer --version");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(4096).read_to_end(&mut out)?;
    }
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Other systems confine commands without nyq's own executable.
#[cfg(not(target_os = "linux"))]
pub fn set_embedded_helper(
    _path: Option<PathBuf>,
    _cwd: &Path,
    _add_dirs: &[PathBuf],
) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn wrap(policy: &Policy, cwd: &Path, argv: Vec<String>) -> anyhow::Result<Vec<String>> {
    let current = match EMBEDDED_HELPER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        Some(helper) => {
            // Again for this command: a session can have its own folder.
            check_embedded_helper(&helper, &writable_roots(policy, cwd))?;
            helper
        }
        None => std::env::current_exe()?,
    };
    let over = std::env::var_os("NYQ_SANDBOX_HELPER").map(PathBuf::from);
    let exe = trusted_helper(&current, over.as_deref())?;
    Ok(linux::helper_args(
        &exe,
        &writable_roots(policy, cwd),
        policy,
        argv,
    ))
}

#[cfg(target_os = "macos")]
fn wrap(policy: &Policy, cwd: &Path, argv: Vec<String>) -> anyhow::Result<Vec<String>> {
    let writable = writable_roots(policy, cwd);
    let discovered = if policy.git_writable && !policy.hide_git_credentials {
        GitTargets::default()
    } else {
        git_targets(cwd, &writable)
    };
    let mut credentials = if policy.expose_credentials && !policy.hide_git_credentials {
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
    let mut v = vec![
        "/usr/bin/sandbox-exec".to_string(),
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
fn wrap(_policy: &Policy, _cwd: &Path, _argv: Vec<String>) -> anyhow::Result<Vec<String>> {
    anyhow::bail!("sandboxing is not supported on this platform")
}

/// A macOS Seatbelt (SBPL) profile allowing writes only under `roots`.
/// `git.required`/`git.readonly` list the `.git` paths that stay read-only
/// and `git.pin` the directories that must not be moved aside; deny rules
/// come last because Seatbelt lets later rules win.
/// Production builds the profile with the live credential list through
/// [`seatbelt_profile_with_credentials`]; this form is for tests, and it keeps
/// the Seatbelt builder compiled (and linted) on every platform.
#[allow(dead_code)]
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
    s.push_str("(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.securityd\\\\..*\"))\n");
    if !macos_allow_pasteboard {
        // The pasteboard is a user-session credential read and a silent
        // exfiltration handoff. `com.apple.pasteboard.1` is the long-standing
        // service; the family regex covers numbered variants without opening
        // unrelated services. The user-level macos_allow_pasteboard setting
        // omits these denies when a workflow genuinely needs clipboard IPC.
        s.push_str("(deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n");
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
    s.push_str("(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.lsd\\\\..*\"))\n");
    // launchctl and any other client submit jobs through these bootstrap
    // domains. Normal posix_spawn neither looks them up nor creates a launchd
    // job, so the operation deny does not affect ordinary dev tools.
    s.push_str(
        "(deny mach-lookup (global-name-regex \"^com\\\\.apple\\\\.xpc\\\\.launchd\\\\.domain\\\\.\"))\n",
    );
    s.push_str("(deny job-creation)\n");
    s.push_str("(deny file-write*)\n");
    // Without a filter the rule would allow every write.
    if !roots.is_empty() {
        s.push_str("(allow file-write*");
        for r in roots {
            let kind = if r.is_dir() { "subpath" } else { "literal" };
            s.push_str(&format!(" ({kind} {})", quote(r)));
        }
        s.push_str(")\n");
    }
    // SBPL allows above override the initial write deny. Package-manager
    // credential files often live inside cache homes (`~/.gradle`,
    // `~/.m2`, a custom CARGO_HOME), so even a user-approved writable cache
    // root must not make them mutable. Reads remain controlled separately by
    // `hide_credentials`; writes are denied unconditionally.
    for p in credentials {
        s.push_str(&format!("(deny file-write* (literal {}))\n", quote(p)));
        s.push_str(&format!("(deny file-write* (subpath {}))\n", quote(p)));
    }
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
        if network {
            // Connecting to a Unix socket is a network operation, so the read
            // deny alone would leave an SSH agent listed above reachable.
            for p in credentials {
                s.push_str(&format!("(deny network-outbound (literal {}))\n", quote(p)));
                s.push_str(&format!("(deny network-outbound (subpath {}))\n", quote(p)));
            }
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
    dirs.extend(cache::linked_sources());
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
    return if Path::new("/usr/bin/sandbox-exec").exists() {
        Ok(())
    } else {
        Err("/usr/bin/sandbox-exec not found".into())
    };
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
        if !policy.network && abi < 4 {
            reasons.push(format!("Landlock ABI v{abi} cannot deny TCP"));
        }
        if !(policy.network && policy.unix_sockets)
            && !(linux::seccomp::supported() && linux::seccomp::available())
        {
            reasons.push(if policy.network {
                "no seccomp socket filter: unix sockets stay open".into()
            } else {
                "no seccomp socket filter: UDP and unix sockets stay open".into()
            });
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
        enforcement: if Path::new("/usr/bin/sandbox-exec").exists() {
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
    ) -> Vec<String> {
        let mut v = vec![exe.display().to_string(), super::HELPER_ARG.into()];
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
        let mut masks = if spec.expose_credentials && !spec.hide_git_credentials {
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
        // Reaching the network and reaching host daemons (an SSH agent, the
        // keyring, Docker) are separate decisions: Unix sockets stay closed
        // with the network on unless they were allowed explicitly.
        if !(spec.network && spec.unix_sockets) {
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

    /// seccomp-bpf that makes `socket()` fail with EACCES for AF_INET,
    /// AF_INET6 (any type, so UDP too) and AF_UNIX, each unless the policy
    /// allows it. Landlock can only gate TCP; this closes the UDP and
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
        /// AF_UNIX open and `allow_inet` the network families. Kept separate from installation so tests can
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
            // sockets. Fail all three io_uring syscalls with EPERM whenever
            // the filter is installed. Numbers are 425/426/427 on both x86_64 and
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

        /// Install the socket filter; see [`filter_program`].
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

            #[test]
            fn network_access_does_not_open_unix_sockets() {
                let prog = filter_program(false, true);
                let sock = libc::SYS_socket as u32;
                assert_eq!(run(&prog, sock, AUDIT_ARCH, libc::AF_INET as u64), ALLOW);
                assert_eq!(run(&prog, sock, AUDIT_ARCH, libc::AF_INET6 as u64), ALLOW);
                assert_eq!(
                    run(&prog, sock, AUDIT_ARCH, libc::AF_UNIX as u64),
                    EACCES_RET
                );
                assert_eq!(run(&prog, 425, AUDIT_ARCH, 0), EPERM_RET);
                assert_eq!(run(&prog, libc::SYS_openat as u32, AUDIT_ARCH, 0), ALLOW);
                assert_eq!(run(&prog, sock, 0x4000_0028, 0), KILL_RET);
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
                let clone = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC;
                let mut recursive = false;
                let mut tree =
                    libc::syscall(libc::SYS_open_tree, libc::AT_FDCWD, src.as_ptr(), clone);
                if tree < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL)
                {
                    // In a nested user namespace, mounts inherited from the
                    // outer namespace are locked. A non-recursive clone of
                    // their parent fails with EINVAL even though cloning the
                    // subtree (locked children included) is allowed. That is
                    // the bubblewrap case: the workspace is a bind below a
                    // tmpfs, so an ancestor pin only succeeds recursively.
                    recursive = true;
                    tree = libc::syscall(
                        libc::SYS_open_tree,
                        libc::AT_FDCWD,
                        src.as_ptr(),
                        clone | libc::AT_RECURSIVE as u32,
                    );
                }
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
                    // A recursive clone carries submounts along; make them
                    // read-only too so none stays writable under the bind.
                    let flags = if recursive {
                        libc::AT_EMPTY_PATH | libc::AT_RECURSIVE
                    } else {
                        libc::AT_EMPTY_PATH
                    };
                    if libc::syscall(
                        libc::SYS_mount_setattr,
                        tree,
                        c"".as_ptr(),
                        flags,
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
                "submodule" if subsection.is_some() && name == "url" => Some(ConfigValueKind::Url),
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
                    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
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
            static URL_USERINFO: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| {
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
                .args(["config", "--no-includes", "--file"])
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

        /// Create a private temporary directory with an unpredictable name.
        /// The helper can run in a PID namespace, so a name made from its pid
        /// can both be guessed and collide with a concurrent sandbox.
        /// Creation is atomic: an existing path is an error, never reused.
        pub(super) fn private_tempdir(prefix: &str) -> Result<PathBuf, String> {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                // The umask may have removed owner bits.
                .and_then(|()| {
                    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                })
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            Ok(dir)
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
                // Apply every pin and read-only bind that the kernel accepts
                // even when one path fails. In particular, an ancestor that
                // cannot be cloned in a nested namespace must not leave
                // hooks/config writable when the read-only binds themselves
                // would have worked. The caller still gets an explicit
                // partial-protection error afterwards (fatal when strict or
                // when credential masks are in play).
                let mut failures = Vec::new();
                for p in &pins {
                    if let Err(e) = bind(p, false) {
                        failures.push(format!("pin {}: {e}", p.display()));
                    }
                }
                for m in &mounts {
                    if let Err(e) = bind(m, true) {
                        failures.push(format!("read-only {}: {e}", m.display()));
                    }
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
                if !failures.is_empty() {
                    return Err(format!(
                        "{} (rename protection is lost for any failed pin; failed read-only paths stay writable)",
                        failures.join("; ")
                    ));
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
        fn private_tempdirs_are_unique_and_private() {
            use std::os::unix::fs::PermissionsExt;
            let dirs = [(); 2].map(|()| git::private_tempdir("nyq-test-private").unwrap());
            assert_ne!(dirs[0], dirs[1]);
            for dir in dirs {
                let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
                std::fs::remove_dir(&dir).unwrap();
                assert_eq!(mode & 0o777, 0o700);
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
        let note = "nyq sandbox: .git is a file; metadata is not protected (note-test)\n";
        let first = super::first_notes_only(format!("{note}hello\n"));
        assert_eq!(first, format!("{note}hello\n"));
        let again = super::first_notes_only(format!("{note}hello\n"));
        assert_eq!(again, "hello\n");
        let degraded =
            "nyq sandbox: .git metadata stays writable: open_tree /x/.git: denied (note-test)\n";
        assert_eq!(
            super::first_notes_only(format!("{degraded}hello\n")),
            "hello\n"
        );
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
        assert!(
            p.contains("(deny lsopen)"),
            "lsopen operation deny missing from {p}"
        );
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
        let lsd_rule = r#"(deny mach-lookup (global-name-regex "^com\\.apple\\.lsd\\..*"))"#;
        assert!(
            p.contains(lsd_rule),
            "LaunchServices family deny missing from {p}"
        );
        let lsd = regex::Regex::new(r"^com\.apple\.lsd\..*").unwrap();
        for service in [
            "com.apple.lsd.openurl",
            "com.apple.lsd.open",
            "com.apple.lsd.mapdb",
            "com.apple.lsd.modifydb",
            "com.apple.lsd.anything-else",
        ] {
            assert!(
                lsd.is_match(service),
                "{service} should match the lsd family rule"
            );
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
        assert!(!networked.contains("deny network*"));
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
                && networked
                    .contains(r#"(deny mach-lookup (global-name "com.apple.SecurityServer"))"#)
                && networked.contains(r#"(deny mach-lookup (global-name "com.apple.authd"))"#)
                && networked.contains("(deny authorization-right-obtain)\n"),
            "keychain and authorization IPC stay denied with the network on: {networked}"
        );
        assert!(!seatbelt_profile(&[], false, &empty, true, false).contains(".git/hooks"));
        assert!(!seatbelt_profile(&[], false, &empty, true, false).contains("allow file-write"));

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
        // The sandbox gets the physical cwd; macOS temp paths start at the
        // `/var -> /private/var` link, so compare canonical spellings.
        let root_tmp = tempfile::tempdir().unwrap();
        let root = crate::winpath::canonicalize(root_tmp.path()).unwrap();
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        std::fs::create_dir_all(git.join("info")).unwrap();
        let roots = std::slice::from_ref(&root);
        let canon = |p: &Path| crate::winpath::canonicalize(p).unwrap();
        let t = git_targets(root.as_path(), roots);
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
        assert!(t.pin.contains(&canon(root.as_path())), "{t:?}");

        // A `.git` file (worktree pointer) is protected itself plus the real
        // gitdir's shared metadata.
        let main = tempfile::tempdir().unwrap();
        let real_gd = crate::winpath::canonicalize(main.path()).unwrap().join("m");
        std::fs::create_dir_all(real_gd.join("hooks")).unwrap();
        std::fs::write(real_gd.join("config"), "").unwrap();
        let wt = root.as_path().join("wt");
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
        let root_tmp = tempfile::tempdir().unwrap();
        let root = crate::winpath::canonicalize(root_tmp.path()).unwrap();
        let git = root.join(".git");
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
        let t = git_targets(root.as_path(), std::slice::from_ref(&root));
        assert!(
            t.unreadable
                .iter()
                .any(|p| p.ends_with(".git/credential-helper")),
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
                .contains(&(root.as_path().join("custom/hooks"), Ensure::DirAll)),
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
        let root_tmp = tempfile::tempdir().unwrap();
        let root = crate::winpath::canonicalize(root_tmp.path()).unwrap();
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        assert!(!git.join("info").exists());
        let t = git_targets(root.as_path(), std::slice::from_ref(&root));
        assert!(
            t.required.contains(&(git.join("info"), Ensure::Dir)),
            "{t:?}"
        );

        // An existing config.worktree is bound read-only, and with
        // extensions.worktreeConfig it is required even when missing.
        std::fs::write(git.join("config.worktree"), "[core]\n\tbare = false\n").unwrap();
        let t = git_targets(root.as_path(), std::slice::from_ref(&root));
        assert!(t.readonly.contains(&git.join("config.worktree")), "{t:?}");
        std::fs::write(
            git.join("config"),
            "[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        let t = git_targets(root.as_path(), std::slice::from_ref(&root));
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
        let tmp = tempfile::tempdir().unwrap();
        let dir = crate::winpath::canonicalize(tmp.path()).unwrap();
        let repo = dir.join("repo");
        let git = repo.join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("config"), "").unwrap();
        let hooks_target = dir.join("hooks-target");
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
        // Canonical: on macOS the temp directory itself sits under the
        // `/var -> /private/var` link.
        let real_target = crate::winpath::canonicalize(&target).unwrap();
        assert!(
            paths.contains(&real_target),
            "missing canonical .ssh target"
        );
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
            ".cargo/credentials",
            ".cargo/credentials.toml",
            ".npmrc",
            ".pypirc",
            ".gradle/gradle.properties",
            ".m2/settings.xml",
            ".m2/settings-security.xml",
        ] {
            let expected = effective.join(rel);
            assert!(paths.contains(&expected), "missing {expected:?}");
        }
    }

    /// A store located by a variable the scrub drops must be carried to the
    /// helper, or the scrub would unmask it.
    #[test]
    fn stores_named_by_scrubbed_variables_stay_masked() {
        let asked = std::cell::RefCell::new(Vec::new());
        credential_paths_with(&[], &|name| {
            asked.borrow_mut().push(name.to_string());
            None
        });
        for name in asked.into_inner() {
            if !name.starts_with("NYQ_SANDBOX_SOURCE_") && crate::envscrub::denied_in_sandbox(&name)
            {
                assert!(SCRUBBED_STORE_VARS.contains(&name.as_str()), "{name}");
            }
        }
        let store = std::env::temp_dir().join("nyq-custom-store");
        for name in SCRUBBED_STORE_VARS {
            let paths = credential_paths_with(&[], &|asked| {
                (asked == format!("NYQ_SANDBOX_SOURCE_{name}"))
                    .then(|| store.clone().into_os_string())
            });
            assert!(paths.contains(&store), "{name}");
        }
    }

    #[test]
    fn forge_and_agent_locations_are_masked() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let xdg = t.path().join("xdg");
        let run = t.path().join("run");
        let bus = t.path().join("session-bus");
        let mut map = std::collections::HashMap::new();
        for (name, path) in [
            ("GH_CONFIG_DIR", t.path().join("gh")),
            ("GLAB_CONFIG_DIR", t.path().join("glab")),
            ("TEA_CONFIG_DIR", t.path().join("tea")),
            ("HUB_CONFIG", t.path().join("hub")),
            ("XDG_CONFIG_HOME", xdg.clone()),
            ("XDG_RUNTIME_DIR", run.clone()),
        ] {
            map.insert(name, path.into_os_string());
        }
        map.insert(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("tcp:host=x;unix:path={},guid=1f", bus.display()).into(),
        );
        let paths =
            credential_paths_with(std::slice::from_ref(&home), &|name| map.get(name).cloned());
        // An override does not expose the default location.
        let mut expected: Vec<PathBuf> = [
            ".config/gh",
            ".config/git/credentials",
            ".config/glab-cli",
            ".config/tea",
            ".config/hub",
            ".config/ssh",
            ".local/share/ssh",
        ]
        .iter()
        .map(|rel| home.join(rel))
        .collect();
        expected.extend(["gh", "glab", "tea", "hub"].map(|leaf| t.path().join(leaf)));
        expected.extend(["gh", "git/credentials", "glab-cli", "tea", "hub"].map(|r| xdg.join(r)));
        expected.push(bus);
        if cfg!(target_os = "linux") {
            expected.extend(["gnupg", "keyring", "bus"].map(|r| run.join(r)));
        }
        for path in expected {
            assert!(paths.contains(&path), "missing {path:?}");
        }
    }

    #[test]
    fn seatbelt_denies_connecting_to_agent_sockets_with_the_network_on() {
        let sock = PathBuf::from("/private/tmp/agent.sock");
        let profile = |network, hide| {
            seatbelt_profile_with_credentials(
                &[],
                network,
                &GitTargets::default(),
                hide,
                false,
                std::slice::from_ref(&sock),
            )
        };
        let rule = "(deny network-outbound (literal \"/private/tmp/agent.sock\"))";
        assert!(profile(true, true).contains(rule));
        assert!(!profile(true, false).contains(rule));
        assert!(profile(false, true).contains("(deny network*)"));
    }

    /// The generated profile must be valid and hold on a real Mac: a syntax
    /// error in it would fail every sandboxed command.
    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_accepts_the_profile_and_enforces_it() {
        // Unix socket paths are limited to about 100 bytes.
        let dir = tempfile::Builder::new()
            .prefix("nyq")
            .tempdir_in("/private/tmp")
            .unwrap();
        let (secret, open) = (dir.path().join("secret"), dir.path().join("open"));
        std::fs::write(&secret, "hidden").unwrap();
        std::fs::write(&open, "visible").unwrap();
        let (hidden_sock, open_sock) = (dir.path().join("a.sock"), dir.path().join("b.sock"));
        let _hidden = std::os::unix::net::UnixListener::bind(&hidden_sock).unwrap();
        let _open = std::os::unix::net::UnixListener::bind(&open_sock).unwrap();
        for network in [true, false] {
            let profile = seatbelt_profile_with_credentials(
                &[],
                network,
                &GitTargets::default(),
                true,
                false,
                &[secret.clone(), hidden_sock.clone()],
            );
            let run = |program: &str, args: &[&std::ffi::OsStr]| {
                std::process::Command::new("/usr/bin/sandbox-exec")
                    .args(["-p", &profile, program])
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap()
            };
            let read = run("/bin/cat", &[open.as_os_str()]);
            assert!(read.status.success(), "network {network}: {read:?}");
            let read = run("/bin/cat", &[secret.as_os_str()]);
            assert!(!read.status.success(), "network {network}: {read:?}");
            // Not `nc -zU`: it fails on macOS even without a sandbox.
            let connect = |sock: &Path| {
                let script = "use IO::Socket::UNIX; \
                    print IO::Socket::UNIX->new(Peer => shift) ? 'connected' : $!";
                let out = run(
                    "/usr/bin/perl",
                    &["-e".as_ref(), script.as_ref(), sock.as_os_str()],
                );
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            let denied = "Operation not permitted";
            assert_eq!(connect(&hidden_sock), denied, "network {network}");
            let expected = if network { "connected" } else { denied };
            assert_eq!(connect(&open_sock), expected, "network {network}");
        }
    }

    #[test]
    fn custom_cargo_and_npm_credential_locations_are_masked() {
        let home = tempfile::tempdir().unwrap();
        let mut map = std::collections::HashMap::new();
        let cargo = home.path().join("cargo-home");
        let npmrc = home.path().join("custom-npmrc");
        let pipconf = home.path().join("pip.conf");
        let gradle = home.path().join("gradle-home");
        map.insert(
            "NYQ_SANDBOX_SOURCE_CARGO_HOME",
            cargo.clone().into_os_string(),
        );
        map.insert(
            "NYQ_SANDBOX_SOURCE_GRADLE_USER_HOME",
            gradle.clone().into_os_string(),
        );
        map.insert("npm_config_userconfig", npmrc.clone().into_os_string());
        map.insert("PIP_CONFIG_FILE", pipconf.clone().into_os_string());
        let getenv = |name: &str| map.get(name).cloned();
        let paths = credential_paths_with(&[home.path().to_path_buf()], &getenv);
        assert!(paths.contains(&cargo.join("credentials")));
        assert!(paths.contains(&cargo.join("credentials.toml")));
        assert!(paths.contains(&npmrc));
        assert!(paths.contains(&pipconf));
        assert!(paths.contains(&gradle.join("gradle.properties")));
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
