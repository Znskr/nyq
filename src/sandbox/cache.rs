//! Per-workspace toolchain cache redirection.
//!
//! The sandbox cannot let a checkout write the user's shared package caches:
//! cache entries are inputs to later builds of unrelated projects, so a write
//! there is a cross-project supply-chain write. Instead, workspace-write
//! commands receive cache environment variables pointing at a nyq-managed
//! directory for this workspace. Existing global cache data is seeded into
//! that directory as a read-through snapshot: files are clone/reflink copies
//! where the filesystem supports them, small metadata files are copied, and
//! large files fall back to symlinks. A symlinked large artifact remains
//! readable, but an attempt to rewrite it in place is denied because the
//! target is outside the writable roots; replacement writes land in the
//! private directory. New cache entries are always private to the workspace.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{Mode, Policy};

/// One global cache directory mirrored into the private cache tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheView {
    pub source: PathBuf,
    pub target: PathBuf,
}

/// Environment and seed data for one sandboxed command's private caches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub root: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub views: Vec<CacheView>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn workspace_id(cwd: &Path) -> String {
    let cwd = crate::winpath::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        cwd.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = cwd.to_string_lossy().as_bytes().to_vec();
    let id = hex(&Sha256::digest(&bytes));
    id[..32].to_string()
}

fn state_base(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(xdg) = getenv("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("nyq");
    }
    if cfg!(target_os = "macos") {
        home.join("Library/Caches/nyq")
    } else {
        home.join(".local/state/nyq")
    }
}

/// The cache root shared by all commands for one workspace.
pub fn root_for(home: &Path, cwd: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    state_base(home, getenv)
        .join("sandbox-cache")
        .join(workspace_id(cwd))
}

fn env_path(getenv: &dyn Fn(&str) -> Option<OsString>, names: &[&str]) -> Option<PathBuf> {
    names
        .iter()
        .find_map(|name| getenv(name).filter(|v| !v.is_empty()).map(PathBuf::from))
}

fn native_cache(home: &Path, xdg: &Path, leaf: &str, mac_leaf: Option<&str>) -> PathBuf {
    if cfg!(target_os = "macos") && xdg == home.join("Library/Caches") {
        home.join("Library/Caches").join(mac_leaf.unwrap_or(leaf))
    } else {
        xdg.join(leaf)
    }
}

#[derive(Clone, Debug)]
struct Locations {
    xdg: PathBuf,
    cargo: PathBuf,
    npm: PathBuf,
    pnpm_cache: PathBuf,
    pnpm_store: PathBuf,
    yarn: PathBuf,
    pip: PathBuf,
    uv: PathBuf,
    go_build: PathBuf,
    go_mod: PathBuf,
    gradle: PathBuf,
    maven_repository: PathBuf,
    sccache: PathBuf,
    ccache: PathBuf,
    pre_commit: PathBuf,
    homebrew: PathBuf,
}

fn locations(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> Locations {
    let xdg = env_path(getenv, &["XDG_CACHE_HOME"]).unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            home.join("Library/Caches")
        } else {
            home.join(".cache")
        }
    });
    let cargo = env_path(getenv, &["CARGO_HOME"]).unwrap_or_else(|| home.join(".cargo"));
    let npm = env_path(getenv, &["npm_config_cache", "NPM_CONFIG_CACHE"])
        .unwrap_or_else(|| home.join(".npm"));
    let pnpm_cache = env_path(
        getenv,
        &[
            "pnpm_config_cache_dir",
            "PNPM_CONFIG_CACHE_DIR",
            "npm_config_cache_dir",
            "NPM_CONFIG_CACHE_DIR",
        ],
    )
    .unwrap_or_else(|| native_cache(home, &xdg, "pnpm", None));
    let pnpm_store = env_path(
        getenv,
        &[
            "pnpm_config_store_dir",
            "PNPM_CONFIG_STORE_DIR",
            "npm_config_store_dir",
            "NPM_CONFIG_STORE_DIR",
            "PNPM_STORE_PATH",
        ],
    )
    .unwrap_or_else(|| {
        if let Some(pnpm_home) = env_path(getenv, &["PNPM_HOME"]) {
            return pnpm_home.join("store");
        }
        if cfg!(target_os = "macos") {
            home.join("Library/pnpm/store")
        } else if let Some(data) = env_path(getenv, &["XDG_DATA_HOME"]) {
            data.join("pnpm/store")
        } else {
            let modern = home.join(".local/share/pnpm/store");
            if modern.exists() || !home.join(".pnpm-store").exists() {
                modern
            } else {
                home.join(".pnpm-store")
            }
        }
    });
    let yarn = env_path(getenv, &["YARN_CACHE_FOLDER"])
        .unwrap_or_else(|| native_cache(home, &xdg, "yarn", Some("Yarn")));
    let pip = env_path(getenv, &["PIP_CACHE_DIR"])
        .unwrap_or_else(|| native_cache(home, &xdg, "pip", None));
    let uv =
        env_path(getenv, &["UV_CACHE_DIR"]).unwrap_or_else(|| native_cache(home, &xdg, "uv", None));
    let go_build = env_path(getenv, &["GOCACHE"])
        .unwrap_or_else(|| native_cache(home, &xdg, "go-build", None));
    let go_mod = env_path(getenv, &["GOMODCACHE"]).unwrap_or_else(|| {
        env_path(getenv, &["GOPATH"])
            .and_then(|p| std::env::split_paths(&p).next())
            .map(|p| p.join("pkg/mod"))
            .unwrap_or_else(|| home.join("go/pkg/mod"))
    });
    let gradle = env_path(getenv, &["GRADLE_USER_HOME"]).unwrap_or_else(|| home.join(".gradle"));
    let maven_repository = home.join(".m2/repository");
    let sccache = env_path(getenv, &["SCCACHE_DIR"])
        .unwrap_or_else(|| native_cache(home, &xdg, "sccache", None));
    let ccache = env_path(getenv, &["CCACHE_DIR"])
        .unwrap_or_else(|| native_cache(home, &xdg, "ccache", None));
    let pre_commit = env_path(getenv, &["PRE_COMMIT_HOME"])
        .unwrap_or_else(|| native_cache(home, &xdg, "pre-commit", None));
    let homebrew = env_path(getenv, &["HOMEBREW_CACHE"])
        .unwrap_or_else(|| native_cache(home, &xdg, "Homebrew", None));
    Locations {
        xdg,
        cargo,
        npm,
        pnpm_cache,
        pnpm_store,
        yarn,
        pip,
        uv,
        go_build,
        go_mod,
        gradle,
        maven_repository,
        sccache,
        ccache,
        pre_commit,
        homebrew,
    }
}

fn push_env(env: &mut Vec<(OsString, OsString)>, name: &str, path: &Path) {
    env.push((OsString::from(name), path.to_path_buf().into_os_string()));
}

fn push_view(views: &mut Vec<CacheView>, source: PathBuf, target: PathBuf) {
    if source != target
        && !views
            .iter()
            .any(|v| v.source == source && v.target == target)
    {
        views.push(CacheView { source, target });
    }
}

fn plan_with(home: &Path, cwd: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> Plan {
    let l = locations(home, getenv);
    let root = root_for(home, cwd, getenv);
    let xdg = root.join("xdg-cache");
    let cargo = root.join("cargo-home");
    let npm = root.join("npm-cache");
    let pnpm_store = root.join("pnpm-store");
    let go_mod = root.join("go-mod");
    let gradle = root.join("gradle-home");
    let maven = root.join("maven-repository");

    let mut env = Vec::new();
    push_env(&mut env, "XDG_CACHE_HOME", &xdg);
    push_env(&mut env, "CARGO_HOME", &cargo);
    for name in ["npm_config_cache", "NPM_CONFIG_CACHE"] {
        push_env(&mut env, name, &npm);
    }
    for name in [
        "pnpm_config_cache_dir",
        "PNPM_CONFIG_CACHE_DIR",
        "npm_config_cache_dir",
        "NPM_CONFIG_CACHE_DIR",
    ] {
        push_env(&mut env, name, &xdg.join("pnpm"));
    }
    for name in [
        "pnpm_config_store_dir",
        "PNPM_CONFIG_STORE_DIR",
        "npm_config_store_dir",
        "NPM_CONFIG_STORE_DIR",
        "PNPM_STORE_PATH",
    ] {
        push_env(&mut env, name, &pnpm_store);
    }
    push_env(&mut env, "YARN_CACHE_FOLDER", &xdg.join("yarn"));
    push_env(&mut env, "PIP_CACHE_DIR", &xdg.join("pip"));
    push_env(&mut env, "UV_CACHE_DIR", &xdg.join("uv"));
    push_env(&mut env, "GOCACHE", &xdg.join("go-build"));
    push_env(&mut env, "GOMODCACHE", &go_mod);
    push_env(&mut env, "GRADLE_USER_HOME", &gradle);
    push_env(&mut env, "SCCACHE_DIR", &xdg.join("sccache"));
    push_env(&mut env, "CCACHE_DIR", &xdg.join("ccache"));
    push_env(&mut env, "PRE_COMMIT_HOME", &xdg.join("pre-commit"));
    push_env(&mut env, "HOMEBREW_CACHE", &xdg.join("Homebrew"));
    push_env(&mut env, "HOMEBREW_LOGS", &root.join("homebrew-logs"));
    push_env(&mut env, "HOMEBREW_TEMP", &root.join("homebrew-temp"));

    // Maven has no cache-only environment variable. Maven 3.9+ prepends
    // MAVEN_ARGS to the command line; older versions ignore it and keep the
    // failing default (the error hint explains the override).
    let repo_arg = format!("-Dmaven.repo.local={}", maven.display());
    let maven_args = getenv("MAVEN_ARGS")
        .filter(|v| !v.is_empty())
        .map(|v| format!("{} {repo_arg}", v.to_string_lossy()))
        .unwrap_or(repo_arg);
    env.push((OsString::from("MAVEN_ARGS"), OsString::from(maven_args)));

    let mut views = Vec::new();
    push_view(&mut views, l.cargo.join("registry"), cargo.join("registry"));
    push_view(&mut views, l.cargo.join("git"), cargo.join("git"));
    push_view(&mut views, l.npm.join("_cacache"), npm.join("_cacache"));
    for (source, leaf) in [
        (&l.pip, "pip"),
        (&l.uv, "uv"),
        (&l.pnpm_cache, "pnpm"),
        (&l.yarn, "yarn"),
        (&l.go_build, "go-build"),
        (&l.sccache, "sccache"),
        (&l.ccache, "ccache"),
        (&l.pre_commit, "pre-commit"),
        (&l.homebrew, "Homebrew"),
    ] {
        push_view(&mut views, source.clone(), xdg.join(leaf));
    }
    push_view(&mut views, l.pnpm_store, pnpm_store);
    push_view(&mut views, l.go_mod, go_mod);
    for leaf in ["caches", "wrapper", "jdks"] {
        push_view(&mut views, l.gradle.join(leaf), gradle.join(leaf));
    }
    push_view(&mut views, l.maven_repository, maven);

    Plan { root, env, views }
}

/// The private-cache environment for a workspace-write command. Read-only
/// commands deliberately do not get a writable cache, and shared-cache mode
/// deliberately uses the real locations instead.
pub fn plan(policy: &Policy, cwd: &Path) -> Option<Plan> {
    if policy.mode != Mode::WorkspaceWrite || policy.shared_caches {
        return None;
    }
    // Unit tests run commands in many throwaway workspaces. Mirroring the
    // developer's real caches for each would take minutes and leave the copies
    // behind in the real home.
    #[cfg(test)]
    {
        static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let home = HOME.get_or_init(|| tempfile::tempdir().expect("a temporary home"));
        Some(plan_with(home.path(), cwd, &|_| None))
    }
    #[cfg(not(test))]
    {
        let home = super::effective_home()?;
        Some(plan_with(&home, cwd, &|name| std::env::var_os(name)))
    }
}

fn dedup(paths: &mut Vec<PathBuf>) {
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
}

/// Real global cache roots a `shared_caches` user opts into. This list is
/// deliberately cache-shaped; toolchains themselves (rustup toolchains,
/// cargo-installed binaries, Homebrew prefixes) stay unwritable.
pub fn shared_roots_with(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let l = locations(home, getenv);
    let mut out = vec![
        l.xdg,
        // Cargo keeps credential files and installed-binary metadata beside
        // its caches. Grant only the cache trees; the package-cache lock
        // files are separate exact file rules below.
        l.cargo.join("registry"),
        l.cargo.join("git"),
        l.npm,
        l.pnpm_cache,
        l.pnpm_store,
        l.yarn,
        l.pip,
        l.uv,
        l.go_build,
        l.go_mod,
        // `gradle.properties` can carry tokens, so the home itself stays
        // closed even in shared-cache mode.
        l.gradle.join("caches"),
        l.gradle.join("wrapper"),
        l.gradle.join("jdks"),
        l.maven_repository,
        l.sccache,
        l.ccache,
        l.pre_commit,
        l.homebrew,
    ];
    dedup(&mut out);
    out
}

pub fn shared_roots() -> Vec<PathBuf> {
    let Some(home) = super::effective_home() else {
        return Vec::new();
    };
    shared_roots_with(&home, &|name| std::env::var_os(name))
}

fn cargo_lock_files_with(home: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let cargo = env_path(getenv, &["CARGO_HOME"]).unwrap_or_else(|| home.join(".cargo"));
    [".package-cache", ".package-cache-mutate", ".global-cache"]
        .iter()
        .map(|name| cargo.join(name))
        .collect()
}

/// Exact cache bookkeeping files Cargo keeps at the root of CARGO_HOME.
/// Missing ones are prepared as empty files for shared-cache mode; the
/// surrounding directory remains unwritable, so credentials and installed
/// binaries cannot be created or replaced there.
pub fn shared_files() -> Vec<PathBuf> {
    let Some(home) = super::effective_home() else {
        return Vec::new();
    };
    cargo_lock_files_with(&home, &|name| std::env::var_os(name))
}

#[cfg(unix)]
fn private_dir_all(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
fn private_dir_all(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)
}

const MAX_SEED_ENTRIES: usize = 50_000;
const COPY_FILE_BYTES: u64 = 256 * 1024;
const COPY_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const REFRESH_SECS: u64 = 24 * 60 * 60;

#[cfg(target_os = "linux")]
fn clone_file(source: &Path, target: &Path) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let src = std::fs::File::open(source)?;
    let dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let ok = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } == 0;
    if ok {
        if let Ok(md) = std::fs::metadata(source) {
            let _ = std::fs::set_permissions(target, md.permissions());
        }
    } else {
        drop(dst);
        let _ = std::fs::remove_file(target);
    }
    Ok(ok)
}

#[cfg(target_os = "macos")]
fn clone_file(source: &Path, target: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn clonefile(
            src: *const libc::c_char,
            dst: *const libc::c_char,
            flags: libc::c_int,
        ) -> libc::c_int;
    }
    let src = CString::new(source.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let dst = CString::new(target.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    Ok(unsafe { clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn clone_file(_source: &Path, _target: &Path) -> io::Result<bool> {
    Ok(false)
}

#[cfg(unix)]
fn link_file(source: &Path, target: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(source, target)
}

fn fresh_enough(stamp: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(stamp) else {
        return false;
    };
    let Ok(at) = text.trim().parse::<u64>() else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now.saturating_sub(at) < REFRESH_SECS
}

/// Seed one read-through cache view. Existing private entries always win;
/// only missing entries are materialized. Large files on filesystems without
/// clone support become symlinks, which fail closed if a tool attempts an
/// in-place rewrite through them.
pub fn seed_view(source: &Path, target: &Path) -> io::Result<()> {
    if !source.is_dir() {
        return Ok(());
    }
    private_dir_all(target)?;
    // Concurrent sandboxed commands in the same workspace share this cache.
    // Serialize first seeding/refresh so two processes cannot interleave a
    // copy of the same cache entry. The lock file itself is nyq metadata and
    // never mirrors anything from the global cache.
    #[cfg(unix)]
    let _seed_lock = {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(target.join(".nyq-seed.lock"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Some(file)
    };
    #[cfg(not(unix))]
    let _seed_lock: Option<std::fs::File> = None;
    let stamp = target.join(".nyq-seed-stamp");
    if fresh_enough(&stamp) {
        return Ok(());
    }
    let mut entries = 0usize;
    let mut copied = 0u64;
    let mut stack = vec![source.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rel = dir.strip_prefix(source).unwrap_or(Path::new(""));
        private_dir_all(&target.join(rel))?;
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if entries >= MAX_SEED_ENTRIES {
                break;
            }
            entries += 1;
            let src = entry.path();
            let rel = match src.strip_prefix(source) {
                Ok(rel) => rel,
                Err(_) => continue,
            };
            let dst = target.join(rel);
            if dst.exists() || dst.is_symlink() {
                continue;
            }
            let Ok(md) = std::fs::symlink_metadata(&src) else {
                continue;
            };
            if md.is_dir() {
                private_dir_all(&dst)?;
                stack.push(src);
            } else if md.file_type().is_symlink() {
                #[cfg(unix)]
                if let Ok(link) = std::fs::read_link(&src) {
                    let _ = std::os::unix::fs::symlink(link, &dst);
                }
            } else if md.is_file() {
                let mut done = clone_file(&src, &dst).unwrap_or(false);
                if !done && md.len() <= COPY_FILE_BYTES && copied + md.len() <= COPY_TOTAL_BYTES {
                    done = std::fs::copy(&src, &dst).is_ok();
                    if done {
                        copied += md.len();
                    }
                }
                #[cfg(unix)]
                if !done {
                    let _ = link_file(&src, &dst);
                }
            }
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    std::fs::write(stamp, now.to_string())?;
    Ok(())
}

impl Plan {
    /// Create the private tree and seed its read-through views. The state is
    /// user-only; caches can contain package tarballs that embed private
    /// source code.
    pub fn prepare(&self) -> io::Result<()> {
        private_dir_all(&self.root)?;
        for view in &self.views {
            seed_view(&view.source, &view.target)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn getenv<'a>(map: &'a HashMap<&'a str, OsString>) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| map.get(name).cloned()
    }

    #[test]
    fn workspace_roots_are_private_and_stable() {
        let home = Path::new("/home/u");
        let cwd = Path::new("/work/a");
        let env = HashMap::new();
        let a = root_for(home, cwd, &getenv(&env));
        assert_eq!(a, root_for(home, cwd, &getenv(&env)));
        assert_ne!(a, root_for(home, Path::new("/work/b"), &getenv(&env)));
        assert!(
            a.starts_with("/home/u/.local/state/nyq/sandbox-cache") || cfg!(target_os = "macos")
        );
    }

    #[test]
    fn plan_redirects_well_known_toolchain_caches() {
        let home = Path::new("/home/u");
        let cwd = Path::new("/work/a");
        let env = HashMap::new();
        let plan = plan_with(home, cwd, &getenv(&env));
        let get = |name: &str| {
            plan.env
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| PathBuf::from(v))
                .unwrap()
        };
        for name in [
            "XDG_CACHE_HOME",
            "CARGO_HOME",
            "npm_config_cache",
            "PIP_CACHE_DIR",
            "UV_CACHE_DIR",
            "GOCACHE",
            "GOMODCACHE",
            "GRADLE_USER_HOME",
            "SCCACHE_DIR",
            "CCACHE_DIR",
            "PRE_COMMIT_HOME",
        ] {
            assert!(get(name).starts_with(&plan.root), "{name}");
        }
        assert!(plan
            .env
            .iter()
            .any(|(k, v)| k == "MAVEN_ARGS" && v.to_string_lossy().contains("maven.repo.local=")));
        assert!(plan
            .views
            .iter()
            .any(|v| v.source == home.join(".cargo/registry")
                && v.target == get("CARGO_HOME").join("registry")));
        assert!(plan.views.iter().any(|v| v.target == get("GOMODCACHE")));
        assert!(!plan
            .views
            .iter()
            .any(|v| v.source == home.join(".cargo/credentials.toml")));
    }

    #[test]
    fn custom_global_cache_locations_become_read_sources() {
        let home = Path::new("/home/u");
        let cwd = Path::new("/work/a");
        let mut env = HashMap::new();
        env.insert("CARGO_HOME", OsString::from("/custom/cargo"));
        env.insert("PIP_CACHE_DIR", OsString::from("/custom/pip"));
        let plan = plan_with(home, cwd, &getenv(&env));
        assert!(plan
            .views
            .iter()
            .any(|v| v.source == Path::new("/custom/cargo/registry")));
        assert!(plan
            .views
            .iter()
            .any(|v| v.source == Path::new("/custom/pip")));
    }

    #[test]
    fn shared_cache_roots_do_not_open_credential_homes() {
        let home = Path::new("/home/u");
        let env = HashMap::new();
        let roots = shared_roots_with(home, &getenv(&env));
        assert!(roots.contains(&home.join(".cargo/registry")));
        assert!(roots.contains(&home.join(".gradle/caches")));
        assert!(!roots.contains(&home.join(".cargo")));
        assert!(!roots.contains(&home.join(".gradle")));
        let files = cargo_lock_files_with(home, &getenv(&env));
        assert!(files.contains(&home.join(".cargo/.package-cache")));
        assert!(files.contains(&home.join(".cargo/.global-cache")));
    }

    #[cfg(unix)]
    #[test]
    fn seeding_preserves_reads_without_hardlinks() {
        let t = tempfile::tempdir().unwrap();
        let source = t.path().join("source");
        let target = t.path().join("target");
        std::fs::create_dir_all(source.join("sub")).unwrap();
        std::fs::write(source.join("sub/small"), "small").unwrap();
        std::fs::write(
            source.join("large"),
            vec![b'x'; COPY_FILE_BYTES as usize + 1],
        )
        .unwrap();
        seed_view(&source, &target).unwrap();
        assert_eq!(std::fs::read(target.join("sub/small")).unwrap(), b"small");
        assert_eq!(
            std::fs::metadata(target.join("large")).unwrap().len(),
            COPY_FILE_BYTES + 1
        );
        if target.join("large").is_symlink() {
            // The fallback is never a hardlink: rewriting through it is a
            // write to the global path and the sandbox denies it.
            assert_eq!(
                std::fs::read_link(target.join("large")).unwrap(),
                source.join("large")
            );
        }
        // A private replacement never changes the source.
        std::fs::write(target.join("sub/small"), "private").unwrap();
        assert_eq!(std::fs::read(source.join("sub/small")).unwrap(), b"small");
    }
}
