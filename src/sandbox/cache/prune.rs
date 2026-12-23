//! Removing private caches of workspaces nobody has used for a long time.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::seed::{open_dir, same_dir, try_lock, unlink_at};
use crate::tools::safeio::open_subdir;

/// A workspace's caches are removed after this long without a command.
const UNUSED: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const STAMP: &str = ".nyq-pruned";
const REMOVING: &str = ".removing-";

/// The entries of an open directory.
pub(super) fn names(dir: &File) -> io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    // A descriptor of its own, because reading moves the position.
    let own = open_subdir(dir, OsStr::new("."))?;
    // SAFETY: `fdopendir` takes over the descriptor and `closedir` closes it;
    // each entry is copied before the next call.
    unsafe {
        let fd = libc::fcntl(own.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let stream = libc::fdopendir(fd);
        if stream.is_null() {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        let mut out = Vec::new();
        loop {
            let entry = libc::readdir(stream);
            if entry.is_null() {
                break;
            }
            let name = std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
            if name != b"." && name != b".." {
                out.push(OsStr::from_bytes(name).to_os_string());
            }
        }
        libc::closedir(stream);
        Ok(out)
    }
}

/// Remove `name` and everything below it. Links are removed, never followed.
pub(super) fn remove_tree(parent: &File, name: &OsStr) -> io::Result<()> {
    remove_level(parent, name, 0)
}

fn remove_level(parent: &File, name: &OsStr, depth: usize) -> io::Result<()> {
    let gone = |r: io::Result<()>| match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    };
    if unlink_at(parent, name, false).is_ok() {
        return Ok(());
    }
    let dir = match open_subdir(parent, name) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    // Each level keeps a descriptor open. No tool nests this deep.
    if depth > 200 {
        return Err(io::Error::other("directories nested too deeply"));
    }
    // Some tools make their package directories read-only.
    if dir.metadata()?.mode() & 0o700 != 0o700 {
        dir.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    for child in names(&dir)? {
        remove_level(&dir, &child, depth + 1)?;
    }
    gone(unlink_at(parent, name, true))
}

fn is_workspace_id(name: &str) -> bool {
    name.len() == 32
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn older_than(path: &Path, age: Duration) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|at| SystemTime::now().duration_since(at).is_ok_and(|d| d > age))
}

/// When a workspace last ran a command: every command updates the time of the
/// root. Earlier versions of nyq only renewed a stamp in each view.
fn unused(root: &Path) -> bool {
    const VIEWS: &[&str] = &[
        "cargo-home/registry",
        "cargo-home/git",
        "npm-cache/_cacache",
        "pnpm-store",
        "go-mod",
        "maven-repository",
        "gradle-home/caches",
        "gradle-home/wrapper",
        "gradle-home/jdks",
        "xdg-cache/pip",
        "xdg-cache/uv",
        "xdg-cache/pnpm",
        "xdg-cache/yarn",
        "xdg-cache/go-build",
        "xdg-cache/sccache",
        "xdg-cache/ccache",
        "xdg-cache/pre-commit",
        "xdg-cache/Homebrew",
    ];
    older_than(root, UNUSED)
        && VIEWS.iter().all(|view| {
            let stamp = root.join(view).join(".nyq-seed-stamp");
            !stamp.exists() || older_than(&stamp, UNUSED)
        })
}

/// Whether the folder holding all private caches is due for a look.
pub(super) fn due(root: &Path) -> bool {
    root.parent().is_some_and(|base| {
        let stamp = base.join(STAMP);
        std::fs::symlink_metadata(&stamp).is_err() || older_than(&stamp, EVERY)
    })
}

/// Remove the long unused caches beside `current`. Only folders named like
/// nyq's own are touched, and only while no command holds their lock.
pub(super) fn prune(current: &Path) {
    let Some(base) = current.parent() else { return };
    let Ok(dir) = open_dir(base) else { return };
    if !try_lock(&dir, true) {
        return;
    }
    for name in names(&dir).unwrap_or_default() {
        let Some(text) = name.to_str() else { continue };
        if text.strip_prefix(REMOVING).is_some_and(is_workspace_id) {
            // Left over from a run that ended early.
            let _ = remove_tree(&dir, &name);
            continue;
        }
        let path = base.join(&name);
        if !is_workspace_id(text) || path == current || !unused(&path) {
            continue;
        }
        let Ok(root) = open_dir(&path) else { continue };
        // Checked again under the lock: a command may just have started.
        if !try_lock(&root, true) || !same_dir(&root, &path) || !unused(&path) {
            continue;
        }
        let aside = format!("{REMOVING}{text}");
        if std::fs::rename(&path, base.join(&aside)).is_ok() {
            drop(root);
            let _ = remove_tree(&dir, OsStr::new(&aside));
        }
    }
    let _ = std::fs::write(base.join(STAMP), []);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn age(path: &Path, days: u64) {
        let at = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        open_dir(path).unwrap().set_modified(at).unwrap();
    }

    fn cache(base: &Path, name: &str, days: u64) -> PathBuf {
        let root = base.join(name);
        fs::create_dir_all(root.join("go-mod/m@v1")).unwrap();
        fs::write(root.join("go-mod/m@v1/f"), "f").unwrap();
        age(&root, days);
        root
    }

    #[test]
    fn only_long_unused_caches_nobody_holds_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("sandbox-cache");
        let id = |c: &str| c.repeat(32);
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "").unwrap();

        let current = cache(&base, &id("0"), 90);
        let old = cache(&base, &id("1"), 31);
        // Go makes its packages read-only, and caches link out of the tree.
        fs::set_permissions(old.join("go-mod/m@v1"), PermissionsExt::from_mode(0o500)).unwrap();
        std::os::unix::fs::symlink(&outside, old.join("xdg-cache")).unwrap();
        age(&old, 31);
        let recent = cache(&base, &id("2"), 29);
        let in_use = cache(&base, &id("3"), 90);
        let held = open_dir(&in_use).unwrap();
        assert!(try_lock(&held, false));
        let foreign = cache(&base, "my-folder", 90);
        let earlier = cache(&base, &id("4"), 90);
        fs::write(earlier.join("go-mod/.nyq-seed-stamp"), "1").unwrap();
        age(&earlier, 90);
        let elsewhere = cache(dir.path(), "elsewhere", 90);
        std::os::unix::fs::symlink(&elsewhere, base.join(id("5"))).unwrap();
        let leftover = cache(&base, &format!("{REMOVING}{}", id("6")), 0);

        assert!(due(&current));
        prune(&current);
        assert!(!old.exists() && !leftover.exists());
        for kept in [&current, &recent, &in_use, &foreign, &earlier, &elsewhere] {
            assert!(kept.join("go-mod/m@v1/f").exists(), "{}", kept.display());
        }
        assert!(outside.join("keep").exists());
        assert!(!due(&current));

        drop(held);
        // A process that another test is just starting has copies of the
        // locks for a moment; until then the cache is rightly kept.
        for _ in 0..100 {
            prune(&current);
            if !in_use.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!in_use.exists());
    }
}
