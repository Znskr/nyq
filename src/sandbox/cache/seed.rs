//! Filling a workspace's private caches without holding up its commands.
//!
//! A new view starts as one symlink to the shared cache directory, so reads
//! work at once and writes through it fail closed. Real directories are then
//! swapped in level by level, so tools can add entries of their own; each
//! level again links its subdirectories until their turn comes. A command that
//! may use a tool waits briefly for that tool's views, the rest is done in the
//! background, and views without a sign of use stop at a small limit.
//!
//! Sandboxed commands can change this tree while nyq, unconfined, works in it.
//! Every step is therefore relative to a directory opened without following
//! links, and an entry is only replaced while it is still nyq's own link.

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::{CacheView, Plan};
use crate::tools::safeio::{open_read, open_subdir, readlink_at};

const COPY_FILE_BYTES: u64 = 256 * 1024;
const COPY_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
/// Longest wait of a command for the views its tools use.
const WAIT: Duration = Duration::from_secs(2);
/// The same once a command has waited, so a huge cache does not slow each one.
const WAIT_AGAIN: Duration = Duration::from_millis(200);
/// Entries prepared for a view nothing in the workspace points to.
const IDLE_ENTRIES: usize = 2_000;
/// Entries of unpacked wheels copied, newest wheels first.
const WHEEL_ENTRIES: usize = 50_000;
/// Wheels with more entries come after all others.
const LARGE_WHEEL: usize = 2_000;
/// nyq's own directory inside the private root: progress and temporary files.
const STATE_DIR: &str = ".nyq-seed";

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn mkdir_at(dir: &File, name: &OsStr) -> io::Result<()> {
    let c = cstr(name)?;
    // SAFETY: an open directory and a NUL-terminated name.
    check(unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), 0o700) })
}

fn symlink_at(text: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
    let (text, c) = (cstr(text.as_os_str())?, cstr(name)?);
    // SAFETY: as above.
    check(unsafe { libc::symlinkat(text.as_ptr(), dir.as_raw_fd(), c.as_ptr()) })
}

pub(super) fn unlink_at(dir: &File, name: &OsStr, is_dir: bool) -> io::Result<()> {
    let c = cstr(name)?;
    let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: as above.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) })
}

fn rename_at(from: &File, a: &OsStr, to: &File, b: &OsStr) -> io::Result<()> {
    let (a, b) = (cstr(a)?, cstr(b)?);
    // SAFETY: as above.
    check(unsafe { libc::renameat(from.as_raw_fd(), a.as_ptr(), to.as_raw_fd(), b.as_ptr()) })
}

/// Swap two entries in one step.
fn exchange_at(from: &File, a: &OsStr, to: &File, b: &OsStr) -> io::Result<()> {
    let (a, b) = (cstr(a)?, cstr(b)?);
    let (from, to) = (from.as_raw_fd(), to.as_raw_fd());
    #[cfg(target_os = "linux")]
    // SAFETY: as above.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from,
            a.as_ptr(),
            to,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        ) as libc::c_int
    };
    #[cfg(target_os = "macos")]
    // SAFETY: as above.
    let rc = unsafe { libc::renameatx_np(from, a.as_ptr(), to, b.as_ptr(), libc::RENAME_SWAP) };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let rc = {
        let _ = (from, to, a, b);
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    check(rc)
}

fn create_file_at(dir: &File, name: &OsStr) -> io::Result<File> {
    let c = cstr(name)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: as above; a successful call returns a descriptor we own.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags, 0o600) };
    check(fd)?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn is_dir_at(dir: &File, name: &OsStr) -> bool {
    open_subdir(dir, name).is_ok()
}

/// The directory `rel` below `root`, following no link. Missing levels are
/// created when `create` is set.
fn open_below(root: &File, rel: &Path, create: bool) -> io::Result<File> {
    let mut dir = root.try_clone()?;
    for name in rel {
        if create {
            match mkdir_at(&dir, name) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
        }
        dir = open_subdir(&dir, name)?;
    }
    Ok(dir)
}

pub(super) fn open_dir(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

pub(super) fn try_lock(file: &File, exclusive: bool) -> bool {
    let op = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: flock on an open descriptor.
    unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) == 0 }
}

/// Whether `path` still names the opened directory.
pub(super) fn same_dir(file: &File, path: &Path) -> bool {
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Open the private root and mark it used. The shared lock lasts as long as
/// any copy of the descriptor, so a command that inherits it protects its
/// cache from pruning until it and all its children have ended.
fn lock_root(root: &Path) -> io::Result<File> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        super::private_dir_all(root)?;
        match open_dir(root) {
            Ok(dir) => {
                if try_lock(&dir, false) {
                    if same_dir(&dir, root) {
                        let _ = dir.set_modified(SystemTime::now());
                        return Ok(dir);
                    }
                } else {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                        // No locks on this filesystem: pruning cannot take
                        // one either, so it never removes anything here.
                        return Ok(dir);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the cache folder is locked",
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A directory whose contents never change once a tool has created it, such as
/// one unpacked package. It stays a single link: these trees hold most of the
/// files of a cache, and tools only ever add or remove them whole.
fn is_unit(view: &Path, rel: &Path) -> bool {
    let parts: Vec<&str> = rel.iter().map(|p| p.to_str().unwrap_or("")).collect();
    match (view.to_str().unwrap_or(""), parts.as_slice()) {
        ("cargo-home/registry", ["src", _, _]) => true,
        ("cargo-home/git", ["checkouts", _, _]) => true,
        ("xdg-cache/uv", [bucket, _]) => bucket.starts_with("builds-v"),
        ("xdg-cache/uv", [bucket, "checkouts", _, _]) => bucket.starts_with("git-v"),
        ("xdg-cache/pre-commit", [name]) => name.starts_with("repo"),
        ("xdg-cache/yarn", [_, name]) => name.starts_with("npm-"),
        ("go-mod", [first, ..]) => {
            *first != "cache" && parts.last().is_some_and(|name| name.contains('@'))
        }
        ("gradle-home/wrapper", ["dists", _, _, _]) => true,
        ("gradle-home/jdks", [_]) => true,
        _ => false,
    }
}

/// uv installs an unpacked wheel by walking its directory and mistakes a link
/// for a file, so the wheels it can add to must be there whole or not at all.
fn holds_wheels(view: &Path, rel: &Path) -> bool {
    view == Path::new("xdg-cache/uv")
        && rel.components().count() == 1
        && rel.to_str().is_some_and(|r| r.starts_with("archive-v"))
}

/// Words in a command and files in a workspace that point to a view's tools.
fn signs(view: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match view {
        "cargo-home/registry" | "cargo-home/git" => {
            (&["cargo", "rustc", "cross", "maturin"], &["Cargo.toml"])
        }
        "npm-cache/_cacache" | "xdg-cache/pnpm" | "xdg-cache/yarn" | "pnpm-store" => (
            &["npm", "npx", "pnpm", "pnpx", "yarn", "node", "corepack"],
            &["package.json"],
        ),
        "xdg-cache/pip" | "xdg-cache/uv" => (
            &[
                "pip", "pip3", "python", "python3", "uv", "uvx", "tox", "nox", "poetry", "pdm",
                "hatch", "pipx",
            ],
            &[
                "pyproject.toml",
                "requirements.txt",
                "setup.py",
                "uv.lock",
                "Pipfile",
            ],
        ),
        "xdg-cache/go-build" | "go-mod" => (&["go"], &["go.mod", "go.work"]),
        "gradle-home/caches" | "gradle-home/wrapper" | "gradle-home/jdks" => (
            &["gradle", "gradlew"],
            &[
                "build.gradle",
                "build.gradle.kts",
                "settings.gradle",
                "settings.gradle.kts",
            ],
        ),
        "maven-repository" => (&["mvn", "mvnw", "mvnd"], &["pom.xml"]),
        "xdg-cache/sccache" | "xdg-cache/ccache" => (
            &[
                "ccache", "sccache", "gcc", "g++", "cc", "c++", "clang", "clang++", "cmake",
                "make", "ninja", "meson",
            ],
            &["CMakeLists.txt", "Makefile", "meson.build"],
        ),
        "xdg-cache/pre-commit" => (&["pre-commit"], &[".pre-commit-config.yaml"]),
        "xdg-cache/Homebrew" => (&["brew"], &[]),
        _ => (&[], &[]),
    }
}

/// File names in the workspace and its direct subdirectories, enough to tell
/// which tools it uses.
fn marker_files(cwd: &Path) -> std::collections::HashSet<OsString> {
    let mut names = std::collections::HashSet::new();
    let mut dirs = vec![cwd.to_path_buf()];
    for entry in std::fs::read_dir(cwd).into_iter().flatten().flatten() {
        if dirs.len() <= 100 && entry.file_type().is_ok_and(|t| t.is_dir()) {
            dirs.push(entry.path());
        }
    }
    for dir in dirs {
        for entry in std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .take(1000)
        {
            names.insert(entry.file_name());
        }
    }
    names
}

/// How far a view has been prepared, saved below [`STATE_DIR`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// Never prepared.
    New,
    /// A command needed it before it was ready.
    Wanted,
    /// Prepared up to [`IDLE_ENTRIES`].
    Part { fresh: bool },
    /// Prepared completely.
    Full { fresh: bool },
}

fn state_file(rel: &Path) -> OsString {
    OsString::from(rel.to_string_lossy().replace('/', "-"))
}

fn read_state(root: &File, rel: &Path) -> State {
    use std::io::Read;
    let mut text = String::new();
    // Does not wait on a FIFO a command may have put there.
    let read = open_below(root, Path::new(STATE_DIR), false)
        .and_then(|dir| open_read(&dir, &state_file(rel)))
        .and_then(|file| file.take(64).read_to_string(&mut text));
    if read.is_err() {
        return State::New;
    }
    let mut words = text.split_whitespace();
    let word = words.next();
    let fresh = words
        .next()
        .and_then(|at| at.parse::<u64>().ok())
        .is_some_and(|at| now_secs().saturating_sub(at) < REFRESH.as_secs());
    match word {
        Some("full") => State::Full { fresh },
        Some("part") => State::Part { fresh },
        Some("wanted") => State::Wanted,
        _ => State::New,
    }
}

fn write_state(state_dir: &File, rel: &Path, word: &str) -> io::Result<()> {
    use std::io::Write;
    let name = state_file(rel);
    let _ = unlink_at(state_dir, &name, false);
    let mut file = create_file_at(state_dir, &name)?;
    write!(file, "{word} {}", now_secs())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One view being prepared.
struct Job {
    source: PathBuf,
    /// Below the private root.
    rel: PathBuf,
    limit: usize,
    entries: AtomicUsize,
    copied: AtomicU64,
    clones: AtomicBool,
    capped: AtomicBool,
}

struct Queue {
    items: VecDeque<(usize, PathBuf)>,
    busy: usize,
}

struct Seeder<'a> {
    root: &'a File,
    tmp: &'a File,
    jobs: &'a [Job],
    queue: Mutex<Queue>,
    changed: Condvar,
    names: AtomicUsize,
}

impl Seeder<'_> {
    fn tmp_name(&self) -> OsString {
        OsString::from(format!("t{}", self.names.fetch_add(1, Ordering::Relaxed)))
    }

    /// Work until nothing is left. Helpers leave at `until`, so only one
    /// thread keeps the disk busy once no command waits.
    fn work(&self, until: Option<Instant>) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if until.is_some_and(|t| Instant::now() >= t) {
                return;
            }
            let Some((job, rel)) = queue.items.pop_front() else {
                if queue.busy == 0 {
                    self.changed.notify_all();
                    return;
                }
                queue = self
                    .changed
                    .wait_timeout(queue, Duration::from_millis(20))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            };
            queue.busy += 1;
            drop(queue);
            let mut found = Vec::new();
            // A directory that cannot be prepared stays linked: readable.
            let _ = self.directory(&self.jobs[job], &rel, &mut found);
            queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            queue.busy -= 1;
            queue.items.extend(found.into_iter().map(|rel| (job, rel)));
            self.changed.notify_all();
        }
    }

    /// Prepare one directory of a view and report the subdirectories to do.
    fn directory(&self, job: &Job, rel: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
        if job.entries.load(Ordering::Relaxed) >= job.limit {
            job.capped.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let source = if rel.as_os_str().is_empty() {
            job.source.clone()
        } else {
            job.source.join(rel)
        };
        let target = job.rel.join(rel);
        let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
            return Ok(());
        };
        let parent = open_below(self.root, parent, false)?;
        if !readlink_at(&parent, name).is_ok_and(|link| link == source) {
            // Already a private directory: add what is missing.
            let dir = open_subdir(&parent, name)?;
            drop_dangling(&dir, &source);
            return self.fill(job, &source, rel, &dir, true, found);
        }
        let tmp = self.tmp_name();
        mkdir_at(self.tmp, &tmp)?;
        let dir = open_subdir(self.tmp, &tmp)?;
        let mut inner = Vec::new();
        let done = self
            .fill(job, &source, rel, &dir, false, &mut inner)
            .and_then(|()| self.publish(&tmp, &parent, name, &source));
        match done {
            Ok(()) => found.append(&mut inner),
            Err(_) => {
                let _ = super::prune::remove_tree(self.tmp, &tmp);
            }
        }
        done
    }

    /// Put the finished directory in place of the link to `source`.
    fn publish(&self, tmp: &OsStr, parent: &File, name: &OsStr, source: &Path) -> io::Result<()> {
        let ours = |dir: &File, name: &OsStr| readlink_at(dir, name).is_ok_and(|l| l == source);
        match exchange_at(self.tmp, tmp, parent, name) {
            Ok(()) if ours(self.tmp, tmp) => unlink_at(self.tmp, tmp, false),
            Ok(()) => {
                // A command replaced the link meanwhile: its entry wins.
                exchange_at(self.tmp, tmp, parent, name)?;
                Err(io::Error::from(io::ErrorKind::AlreadyExists))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(e),
            Err(_) => {
                // No atomic swap on this filesystem: the name is missing for
                // the moment between the two calls.
                if !ours(parent, name) {
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists));
                }
                unlink_at(parent, name, false)?;
                rename_at(self.tmp, tmp, parent, name)
            }
        }
    }

    /// Mirror the entries of `source` that `dir` does not have.
    fn fill(
        &self,
        job: &Job,
        source: &Path,
        rel: &Path,
        dir: &File,
        live: bool,
        found: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        if holds_wheels(&job.rel, rel) {
            return self.wheels(job, source, dir);
        }
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let (name, path) = (entry.file_name(), entry.path());
            let kind = entry.file_type()?;
            // A directory in use keeps what it got; a new one stays linked.
            if job.entries.fetch_add(1, Ordering::Relaxed) >= job.limit {
                job.capped.store(true, Ordering::Relaxed);
                if live {
                    return Ok(());
                }
                return Err(io::Error::from(io::ErrorKind::QuotaExceeded));
            }
            let result = if kind.is_dir() {
                let child = rel.join(&name);
                let unit = is_unit(&job.rel, &child);
                let linked = symlink_at(&path, dir, &name);
                if !unit {
                    found.push(child);
                }
                linked
            } else if kind.is_symlink() {
                std::fs::read_link(&path).and_then(|link| symlink_at(&link, dir, &name))
            } else if kind.is_file() {
                if live {
                    self.add_file(job, &path, dir, &name)
                } else {
                    job.copy(&path, dir, &name)
                }
            } else {
                Ok(())
            };
            match result {
                Ok(()) => {}
                // Private entries win, and a source entry may vanish.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Copy the newest wheels. Until this is done all of them are readable
    /// through the link; afterwards uv fetches older ones again.
    fn wheels(&self, job: &Job, source: &Path, dir: &File) -> io::Result<()> {
        if job.limit != usize::MAX {
            job.capped.store(true, Ordering::Relaxed);
            return Err(io::Error::from(io::ErrorKind::QuotaExceeded));
        }
        let mut wheels: Vec<(SystemTime, OsString)> = std::fs::read_dir(source)?
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name())))
            .collect();
        wheels.sort_unstable_by(|a, b| b.cmp(a));
        // Everything older was considered when the first one here was copied.
        let known = wheels.iter().position(|(_, name)| exists_at(dir, name));
        wheels.truncate(known.unwrap_or(wheels.len()));
        let mut left = WHEEL_ENTRIES;
        // A few huge wheels must not take the place of hundreds of others.
        let mut large = Vec::new();
        for (_, name) in wheels {
            match count(&source.join(&name), LARGE_WHEEL, 0) {
                Some(entries) if entries <= left => {
                    self.wheel(job, source, dir, &name);
                    left -= entries;
                }
                Some(_) => {}
                None => large.push(name),
            }
        }
        for name in large {
            let Some(entries) = count(&source.join(&name), left, 0) else {
                break;
            };
            self.wheel(job, source, dir, &name);
            left -= entries;
        }
        Ok(())
    }

    fn wheel(&self, job: &Job, source: &Path, dir: &File, name: &OsStr) {
        let tmp = self.tmp_name();
        let copied = self
            .whole(job, &source.join(name), self.tmp, &tmp, 0)
            .and_then(|()| rename_at(self.tmp, &tmp, dir, name));
        if copied.is_err() {
            let _ = super::prune::remove_tree(self.tmp, &tmp);
        }
    }

    /// Copy a directory with everything in it.
    fn whole(
        &self,
        job: &Job,
        source: &Path,
        parent: &File,
        name: &OsStr,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 100 {
            return Err(io::Error::other("directories nested too deeply"));
        }
        mkdir_at(parent, name)?;
        let dir = open_subdir(parent, name)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let (name, path, kind) = (entry.file_name(), entry.path(), entry.file_type()?);
            if kind.is_dir() {
                self.whole(job, &path, &dir, &name, depth + 1)?;
            } else if kind.is_symlink() {
                symlink_at(&std::fs::read_link(&path)?, &dir, &name)?;
            } else if kind.is_file() {
                job.copy(&path, &dir, &name)?;
            }
        }
        Ok(())
    }

    /// Add a file to a directory commands may be reading: complete or not at
    /// all, and never over an existing entry.
    fn add_file(&self, job: &Job, source: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
        if exists_at(dir, name) {
            return Ok(());
        }
        let tmp = self.tmp_name();
        job.copy(source, self.tmp, &tmp)?;
        let (from, to) = (cstr(&tmp)?, cstr(name)?);
        // SAFETY: open directories and NUL-terminated names. Without
        // AT_SYMLINK_FOLLOW a link is itself linked, not its target.
        let linked = check(unsafe {
            libc::linkat(
                self.tmp.as_raw_fd(),
                from.as_ptr(),
                dir.as_raw_fd(),
                to.as_ptr(),
                0,
            )
        });
        let _ = unlink_at(self.tmp, &tmp, false);
        linked
    }
}

/// The entries below `dir`, or None when there are more than `most`.
fn count(dir: &Path, most: usize, depth: usize) -> Option<usize> {
    let mut entries = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        entries += 1;
        if depth < 100 && entry.file_type().is_ok_and(|t| t.is_dir()) {
            entries += count(&entry.path(), most.saturating_sub(entries), depth + 1)?;
        }
        if entries > most {
            return None;
        }
    }
    Some(entries)
}

fn exists_at(dir: &File, name: &OsStr) -> bool {
    let Ok(c) = cstr(name) else {
        return false;
    };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: an open directory, a NUL-terminated name and room for a `stat`.
    unsafe { libc::fstatat(dir.as_raw_fd(), c.as_ptr(), st.as_mut_ptr(), flags) == 0 }
}

/// Remove links into the shared cache whose target is gone, so tools see a
/// missing entry they can fetch again instead of a broken one.
fn drop_dangling(dir: &File, source: &Path) {
    for name in super::prune::names(dir).unwrap_or_default() {
        let path = source.join(&name);
        if readlink_at(dir, &name).is_ok_and(|link| link == path)
            && std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            let _ = unlink_at(dir, &name, false);
        }
    }
}

impl Job {
    /// A private version of a shared file: a copy-on-write clone, a copy when
    /// small, else a link. Never a hard link, which a command could write
    /// through.
    fn copy(&self, source: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
        let mut src = File::open(source)?;
        let meta = src.metadata()?;
        if self.clones.load(Ordering::Relaxed) {
            match clone_file(&src, dir, name, &meta) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
                Err(_) => self.clones.store(false, Ordering::Relaxed),
            }
        }
        if meta.len() <= COPY_FILE_BYTES
            && self.copied.load(Ordering::Relaxed) + meta.len() <= COPY_TOTAL_BYTES
        {
            let mut dst = create_file_at(dir, name)?;
            let copied = io::copy(&mut src, &mut dst).and_then(|n| {
                self.copied.fetch_add(n, Ordering::Relaxed);
                dst.set_permissions(mode_of(&meta))
            });
            if copied.is_ok() {
                return Ok(());
            }
            let _ = unlink_at(dir, name, false);
        }
        symlink_at(source, dir, name)
    }
}

fn mode_of(meta: &std::fs::Metadata) -> std::fs::Permissions {
    std::fs::Permissions::from_mode(meta.mode() & 0o777)
}

#[cfg(target_os = "macos")]
fn clone_file(src: &File, dir: &File, name: &OsStr, _: &std::fs::Metadata) -> io::Result<()> {
    let c = cstr(name)?;
    // SAFETY: open descriptors and a NUL-terminated name.
    check(unsafe { libc::fclonefileat(src.as_raw_fd(), dir.as_raw_fd(), c.as_ptr(), 0) })
}

#[cfg(target_os = "linux")]
fn clone_file(src: &File, dir: &File, name: &OsStr, meta: &std::fs::Metadata) -> io::Result<()> {
    let dst = create_file_at(dir, name)?;
    // SAFETY: two open regular files.
    let cloned =
        check(unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE as _, src.as_raw_fd()) })
            .and_then(|()| dst.set_permissions(mode_of(meta)));
    if cloned.is_err() {
        let _ = unlink_at(dir, name, false);
    }
    cloned
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn clone_file(_: &File, _: &File, _: &OsStr, _: &std::fs::Metadata) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Prepare `jobs` with several threads until `until`, then with this one.
fn run(root: &File, tmp: &File, jobs: &[Job], until: Instant) {
    let seeder = Seeder {
        root,
        tmp,
        jobs,
        queue: Mutex::new(Queue {
            items: (0..jobs.len()).map(|i| (i, PathBuf::new())).collect(),
            busy: 0,
        }),
        changed: Condvar::new(),
        names: AtomicUsize::new(0),
    };
    let helpers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8)) - 1;
    std::thread::scope(|s| {
        for _ in 0..helpers {
            // Too few threads left only means less help.
            let _ = std::thread::Builder::new().spawn_scoped(s, || seeder.work(Some(until)));
        }
        seeder.work(None);
    });
}

impl Plan {
    fn rel<'a>(&self, view: &'a CacheView) -> Option<&'a Path> {
        view.target.strip_prefix(&self.root).ok()
    }

    /// Make every view readable and hold the root open for use. Costs a few
    /// file operations however large the shared caches are.
    pub(super) fn attach(&self) -> io::Result<File> {
        let root = lock_root(&self.root)?;
        for view in &self.views {
            let Some(rel) = self.rel(view) else { continue };
            let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) else {
                continue;
            };
            // Tools expect the directory above a view, such as the Cargo home.
            let parent = open_below(&root, parent, true)?;
            if view.source.is_dir() {
                match symlink_at(&view.source, &parent, name) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
            } else if readlink_at(&parent, name).is_ok_and(|link| link == view.source) {
                let _ = unlink_at(&parent, name, false);
            }
        }
        self.drop_collected(&root);
        Ok(root)
    }

    /// Cargo removes unpacked crates nobody used for a month from the shared
    /// cache, and cannot unpack over the broken links that leaves here. Looked
    /// at now and then, because it checks every link.
    fn drop_collected(&self, root: &File) {
        const EVERY: Duration = Duration::from_secs(10 * 60);
        static LAST: Mutex<Vec<(PathBuf, Instant)>> = Mutex::new(Vec::new());
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            last.retain(|(_, at)| at.elapsed() < EVERY);
            if last.iter().any(|(path, _)| *path == self.root) {
                return;
            }
            last.push((self.root.clone(), Instant::now()));
        }
        for (view, packages) in [
            ("cargo-home/registry", "src"),
            ("cargo-home/git", "checkouts"),
        ] {
            let below = Path::new(view).join(packages);
            let source = self
                .views
                .iter()
                .find(|v| self.rel(v) == Some(Path::new(view)))
                .map(|v| v.source.join(packages));
            let (Some(source), Ok(dir)) = (source, open_below(root, &below, false)) else {
                continue;
            };
            for name in super::prune::names(&dir).unwrap_or_default() {
                if let Ok(group) = open_subdir(&dir, &name) {
                    drop_dangling(&group, &source.join(&name));
                }
            }
        }
    }

    /// Start preparing the views that need it. With `wait`, return only when
    /// those the command may use are ready or [`WAIT`] has passed.
    pub(super) fn seed(&self, root: File, cwd: &Path, script: &str, wait: bool) {
        let words: std::collections::HashSet<&str> = script
            .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '+' | '.')))
            .collect();
        let mut markers = None;
        let mut first = false;
        let (mut wanted, mut idle) = (Vec::new(), Vec::new());
        for view in &self.views {
            let Some(rel) = self.rel(view) else { continue };
            let state = read_state(&root, rel);
            if matches!(state, State::Full { fresh: true }) || !view.source.is_dir() {
                continue;
            }
            let (tools, files) = signs(rel.to_str().unwrap_or(""));
            let used = matches!(state, State::Wanted | State::Full { .. })
                || tools.iter().any(|tool| words.contains(tool))
                || {
                    let names = markers.get_or_insert_with(|| marker_files(cwd));
                    files.iter().any(|f| names.contains(OsStr::new(f)))
                };
            if used {
                // Yesterday's copy is complete enough to start with.
                let ready = matches!(state, State::Full { .. });
                first |= !ready && state != State::Wanted;
                wanted.push((view, rel.to_path_buf(), ready));
            } else if !matches!(state, State::Part { fresh: true }) {
                idle.push((view, rel.to_path_buf(), true));
            }
        }
        let prune = super::prune::due(&self.root);
        if wanted.is_empty() && idle.is_empty() && !prune {
            return;
        }
        let waits: Vec<PathBuf> = wanted
            .iter()
            .filter(|(_, _, ready)| !ready)
            .map(|(_, rel, _)| rel.clone())
            .collect();
        let wait = wait && !waits.is_empty();
        let deadline = Instant::now() + if first { WAIT } else { WAIT_AGAIN };
        let ready = || {
            waits
                .iter()
                .all(|rel| matches!(read_state(&root, rel), State::Full { .. }))
        };
        // One preparer per workspace, in this process or another.
        let locked = loop {
            match seed_lock(&root) {
                Ok(Some(locked)) => break locked,
                Ok(None) if wait && !ready() && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => return,
            }
        };
        let (state_dir, lock, tmp) = locked;
        let job = |limit: usize| {
            move |(view, rel, _): (&CacheView, PathBuf, bool)| Job {
                source: view.source.clone(),
                rel,
                limit,
                entries: AtomicUsize::new(0),
                copied: AtomicU64::new(0),
                clones: AtomicBool::new(true),
                capped: AtomicBool::new(false),
            }
        };
        let wanted: Vec<Job> = wanted.into_iter().map(job(usize::MAX)).collect();
        // A run that ends early leaves word, so the next command goes on.
        for job in &wanted {
            if !matches!(read_state(&root, &job.rel), State::Full { .. }) {
                let _ = write_state(&state_dir, &job.rel, "wanted");
            }
        }
        let idle: Vec<Job> = idle.into_iter().map(job(IDLE_ENTRIES)).collect();
        let private = self.root.clone();
        let (done, finished) = std::sync::mpsc::channel();
        let work = move || {
            let _lock = lock;
            for jobs in [&wanted, &idle] {
                run(&root, &tmp, jobs, deadline);
                for job in jobs {
                    let word = if job.capped.load(Ordering::Relaxed) {
                        "part"
                    } else {
                        "full"
                    };
                    let _ = write_state(&state_dir, &job.rel, word);
                }
                let _ = done.send(());
            }
            if prune {
                super::prune::prune(&private);
            }
        };
        let started = std::thread::Builder::new()
            .name("nyq-caches".into())
            .spawn(work);
        if started.is_ok() && wait {
            let _ = finished.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }

    /// Whether a command was refused at `path` because that view was not
    /// ready. It is then prepared completely.
    pub(super) fn denied(&self, path: &Path, cwd: &Path) -> bool {
        let Some((view, below)) = self
            .views
            .iter()
            .find_map(|v| path.strip_prefix(&v.target).ok().map(|below| (v, below)))
        else {
            return false;
        };
        let (Some(rel), Ok(root)) = (self.rel(view), self.attach()) else {
            return false;
        };
        if matches!(read_state(&root, rel), State::Full { .. })
            || below.ancestors().any(|dir| is_unit(rel, dir))
        {
            return false;
        }
        let marked = open_below(&root, Path::new(STATE_DIR), true)
            .and_then(|dir| write_state(&dir, rel, "wanted"));
        self.seed(root, cwd, "", false);
        marked.is_ok()
    }
}

/// The state directory, its lock and an empty directory for unfinished work;
/// None while another preparer holds the lock.
#[allow(clippy::type_complexity)]
fn seed_lock(root: &File) -> io::Result<Option<(File, File, File)>> {
    let state = open_below(root, Path::new(STATE_DIR), true)?;
    let lock = open_below(&state, Path::new("lock"), true)?;
    if !try_lock(&lock, true) {
        return Ok(None);
    }
    let tmp = OsStr::new("tmp");
    if is_dir_at(&state, tmp) {
        super::prune::remove_tree(&state, tmp)?;
    }
    let tmp = open_below(&state, Path::new(tmp), true)?;
    Ok(Some((state, lock, tmp)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Setup {
        _dir: tempfile::TempDir,
        shared: PathBuf,
        cwd: PathBuf,
        plan: Plan,
    }

    /// A plan with the views `rels`, each mirroring `shared/<rel>`.
    fn setup(rels: &[&str]) -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (shared, cwd) = (base.join("shared"), base.join("work"));
        fs::create_dir_all(&cwd).unwrap();
        let root = base.join("state").join("a".repeat(32));
        let views = rels
            .iter()
            .map(|rel| {
                fs::create_dir_all(shared.join(rel)).unwrap();
                CacheView {
                    source: shared.join(rel),
                    target: root.join(rel),
                }
            })
            .collect();
        let env = Vec::new();
        Setup {
            _dir: dir,
            shared,
            cwd,
            plan: Plan { root, env, views },
        }
    }

    fn put(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    impl Setup {
        fn command(&self, script: &str) {
            let root = self.plan.attach().unwrap();
            self.plan.seed(root, &self.cwd, script, true);
        }

        /// Wait for background work, which holds the preparer's lock.
        fn settle(&self) {
            let root = open_dir(&self.plan.root).unwrap();
            while !matches!(seed_lock(&root), Ok(Some(_))) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn state(&self, rel: &str) -> State {
            read_state(&open_dir(&self.plan.root).unwrap(), Path::new(rel))
        }

        /// Make a finished view due for its daily refresh.
        fn expire(&self, rel: &str) {
            self.settle();
            let file = state_file(Path::new(rel));
            fs::write(self.plan.root.join(STATE_DIR).join(file), "full 1").unwrap();
        }
    }

    const CARGO: &str = "cargo-home/registry";

    #[test]
    fn a_command_can_read_every_cache_before_any_is_prepared() {
        let s = setup(&[CARGO, "pnpm-store"]);
        put(s.shared.join(CARGO).join("cache/r/a.crate"), "a");
        let _root = s.plan.attach().unwrap();
        // One link each, whatever the size of the cache.
        for view in &s.plan.views {
            assert_eq!(fs::read_link(&view.target).unwrap(), view.source);
        }
        let file = s.plan.root.join(CARGO).join("cache/r/a.crate");
        assert_eq!(fs::read(file).unwrap(), b"a");
    }

    #[test]
    fn used_caches_become_private_without_copying_packages() {
        let s = setup(&[CARGO]);
        let shared = s.shared.join(CARGO);
        put(shared.join("src/r/a-1.0.0/src/lib.rs"), "lib");
        put(shared.join("index/r/.cache/a"), "index");
        s.command("cd x && cargo build");
        let own = s.plan.root.join(CARGO);
        assert!(matches!(s.state(CARGO), State::Full { fresh: true }));
        // The unpacked package is one link; everything above it is writable.
        let package = own.join("src/r/a-1.0.0");
        assert_eq!(
            fs::read_link(&package).unwrap(),
            shared.join("src/r/a-1.0.0")
        );
        assert_eq!(fs::read(package.join("src/lib.rs")).unwrap(), b"lib");
        put(own.join("src/r/b-1.0.0/lib.rs"), "new");
        assert!(!shared.join("src/r/b-1.0.0").exists());
        // Small files are copies, never hard links to the shared ones.
        fs::write(own.join("index/r/.cache/a"), "changed").unwrap();
        assert_eq!(fs::read(shared.join("index/r/.cache/a")).unwrap(), b"index");
    }

    #[test]
    fn large_files_are_links_where_the_filesystem_cannot_clone() {
        let s = setup(&[CARGO]);
        let source = s.shared.join("big");
        fs::write(&source, vec![b'x'; COPY_FILE_BYTES as usize + 1]).unwrap();
        let job = Job {
            source: source.clone(),
            rel: PathBuf::from(CARGO),
            limit: 1,
            entries: AtomicUsize::new(0),
            copied: AtomicU64::new(0),
            clones: AtomicBool::new(false),
            capped: AtomicBool::new(false),
        };
        let dir = open_dir(&s.cwd).unwrap();
        job.copy(&source, &dir, OsStr::new("big")).unwrap();
        assert_eq!(fs::read_link(s.cwd.join("big")).unwrap(), source);
    }

    #[test]
    fn private_entries_win_and_new_shared_ones_arrive() {
        let s = setup(&[CARGO]);
        let (shared, own) = (s.shared.join(CARGO), s.plan.root.join(CARGO));
        put(shared.join("cache/r/a"), "shared");
        put(own.join("cache/r/a"), "private");
        put(own.join("cache/r/only"), "private");
        s.command("cargo build");
        assert_eq!(fs::read(own.join("cache/r/a")).unwrap(), b"private");
        put(shared.join("cache/r/b"), "later");
        put(shared.join("cache/r/only"), "shared");
        s.expire(CARGO);
        s.command("cargo build");
        s.settle();
        assert_eq!(fs::read(own.join("cache/r/b")).unwrap(), b"later");
        assert_eq!(fs::read(own.join("cache/r/only")).unwrap(), b"private");
        assert_eq!(fs::read(own.join("cache/r/a")).unwrap(), b"private");
    }

    #[test]
    fn links_planted_by_a_command_are_not_followed() {
        let s = setup(&[CARGO]);
        let (shared, own) = (s.shared.join(CARGO), s.plan.root.join(CARGO));
        put(shared.join("cache/r/a"), "shared");
        s.command("cargo build");
        let outside = s.cwd.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::remove_dir_all(own.join("cache")).unwrap();
        std::os::unix::fs::symlink(&outside, own.join("cache")).unwrap();
        s.expire(CARGO);
        s.command("cargo build");
        s.settle();
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(fs::read_link(own.join("cache")).unwrap(), outside);
    }

    #[test]
    fn crates_removed_from_the_shared_cache_leave_no_broken_link() {
        let s = setup(&[CARGO]);
        let (shared, own) = (s.shared.join(CARGO), s.plan.root.join(CARGO));
        put(shared.join("src/r/a-1.0.0/lib.rs"), "a");
        put(shared.join("src/r/b-1.0.0/lib.rs"), "b");
        s.command("cargo build");
        fs::remove_dir_all(shared.join("src/r/a-1.0.0")).unwrap();
        let dir = open_dir(&own.join("src/r")).unwrap();
        drop_dangling(&dir, &shared.join("src/r"));
        assert!(!own.join("src/r/a-1.0.0").is_symlink());
        assert!(own.join("src/r/b-1.0.0/lib.rs").exists());
    }

    #[test]
    fn a_cache_without_a_sign_of_use_stops_at_the_limit() {
        let s = setup(&["pnpm-store"]);
        let shared = s.shared.join("pnpm-store");
        for i in 0..=IDLE_ENTRIES {
            put(shared.join(format!("{}/{i}", i % 4)), "");
        }
        s.command("ls");
        s.settle();
        let own = s.plan.root.join("pnpm-store");
        assert!(matches!(s.state("pnpm-store"), State::Part { fresh: true }));
        assert!((0..4).any(|i| own.join(i.to_string()).is_symlink()));
        assert!(own.join(format!("0/{IDLE_ENTRIES}")).exists());
        // A refused write asks for the rest.
        assert!(s.plan.denied(&own.join("3/new"), &s.cwd));
        s.settle();
        // A process another test starts can hold the lock closed above for a
        // moment; the next refused write asks again.
        for _ in 0..1000 {
            if matches!(s.state("pnpm-store"), State::Full { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            s.plan.denied(&own.join("3/new"), &s.cwd);
            s.settle();
        }
        assert!(matches!(s.state("pnpm-store"), State::Full { .. }));
        assert!((0..4).all(|i| !own.join(i.to_string()).is_symlink()));
        assert!(!s.plan.denied(&own.join("3/new"), &s.cwd));
        // A project that uses the tool gets all of it at once.
        let s = setup(&["pnpm-store"]);
        put(s.shared.join("pnpm-store/0/a"), "");
        put(s.cwd.join("web/package.json"), "{}");
        s.command("make");
        assert!(!s.plan.root.join("pnpm-store/0").is_symlink());
    }

    #[test]
    fn unpacked_wheels_are_whole_directories() {
        let s = setup(&["xdg-cache/uv"]);
        let shared = s.shared.join("xdg-cache/uv/archive-v0");
        put(shared.join("one/pkg/sub/a.py"), "a");
        s.command("uv sync");
        let own = s.plan.root.join("xdg-cache/uv/archive-v0");
        for dir in ["", "one", "one/pkg", "one/pkg/sub"] {
            assert!(!own.join(dir).is_symlink(), "{dir}");
        }
        assert_eq!(fs::read(own.join("one/pkg/sub/a.py")).unwrap(), b"a");
        put(shared.join("two/b.py"), "b");
        s.expire("xdg-cache/uv");
        s.command("uv sync");
        s.settle();
        assert_eq!(fs::read(own.join("two/b.py")).unwrap(), b"b");
    }

    #[test]
    fn concurrent_commands_always_see_every_entry() {
        let s = setup(&[CARGO]);
        let (shared, own) = (s.shared.join(CARGO), s.plan.root.join(CARGO));
        for i in 0..300 {
            put(shared.join(format!("index/{}/{i}", i % 30)), "x");
        }
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    s.command("cargo build");
                    for i in 0..300 {
                        let file = own.join(format!("index/{}/{i}", i % 30));
                        assert_eq!(fs::read(file).unwrap(), b"x");
                    }
                });
            }
        });
        s.settle();
        assert_eq!(fs::read_dir(own.join("index")).unwrap().count(), 30);
    }
}
