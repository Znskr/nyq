//! Bounded, in-memory snapshots of this session's file mutations.

use std::collections::VecDeque;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::sandbox::Mode;

const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_ENTRIES: usize = 100;

#[derive(Clone, Debug)]
enum Before {
    Bytes(Vec<u8>),
    Missing,
    Unavailable(String),
}

#[derive(Clone, Debug)]
struct Entry {
    path: PathBuf,
    cwd: PathBuf,
    mode: Mode,
    before: Before,
    missing_dirs: Vec<PathBuf>,
}

/// Read a regular file for a before-image without ever blocking on a FIFO
/// or opening a device/socket. Symlinks are followed as before, but both the
/// link target and the finally opened descriptor must be regular files.
fn snapshot_file(path: &Path) -> Before {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Before::Missing,
        Err(e) => return Before::Unavailable(format!("could not inspect the original file: {e}")),
    };
    if !meta.is_file() && !meta.file_type().is_symlink() {
        return Before::Unavailable("the original path is not a regular file".into());
    }
    if meta.file_type().is_symlink()
        && fs::metadata(path).is_ok_and(|m| !m.is_file())
    {
        return Before::Unavailable("the original path is not a regular file".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Before::Missing,
        Err(e) => return Before::Unavailable(format!("could not read the original file: {e}")),
    };
    match file.metadata() {
        Ok(m) if !m.is_file() => {
            return Before::Unavailable("the original path is not a regular file".into())
        }
        Err(e) => return Before::Unavailable(format!("could not inspect the original file: {e}")),
        _ => {}
    }
    let mut bytes = Vec::new();
    match file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() <= MAX_BYTES => Before::Bytes(bytes),
        Ok(_) => Before::Unavailable("file exceeded the 10 MB snapshot limit".into()),
        Err(e) => Before::Unavailable(format!("could not read the original file: {e}")),
    }
}

#[derive(Clone, Debug, Default)]
pub struct UndoLog {
    entries: VecDeque<Entry>,
}

impl UndoLog {
    /// Capture before running a call that writes `paths` (from
    /// `Tool::effects`); discard the entry if the tool fails.
    pub fn snapshot(&mut self, cwd: &Path, mode: Mode, paths: &[PathBuf]) {
        for path in paths {
            self.snapshot_one(cwd, mode, path);
        }
    }

    fn snapshot_one(&mut self, cwd: &Path, mode: Mode, path: &Path) {
        if path.as_os_str().is_empty() {
            return;
        }
        let cwd = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let path = cwd.join(path);
        let before = snapshot_file(&path);
        let mut missing_dirs = Vec::new();
        if matches!(before, Before::Missing) {
            let mut parent = path.parent();
            while let Some(dir) = parent {
                if dir.exists() || dir == cwd {
                    break;
                }
                missing_dirs.push(dir.to_path_buf());
                parent = dir.parent();
            }
        }
        if self.entries.len() == MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            path,
            cwd,
            mode,
            before,
            missing_dirs,
        });
    }

    pub fn append(&mut self, other: Self) {
        self.entries.extend(other.entries);
        while self.entries.len() > MAX_ENTRIES {
            self.entries.pop_front();
        }
    }

    #[cfg(test)]
    pub fn discard_last(&mut self) {
        self.entries.pop_back();
    }

    /// Restore unconditionally, including over subsequent external edits.
    /// Failed filesystem restores remain available for retry. Unavailable
    /// snapshots are consumed so an earlier mutation can still be undone.
    pub fn undo(&mut self) -> Result<String> {
        let entry = self.entries.back().context("Nothing to undo.")?;
        let display = entry
            .path
            .strip_prefix(&entry.cwd)
            .unwrap_or(&entry.path)
            .display();
        let message = match &entry.before {
            Before::Bytes(bytes) => {
                restore_bytes(&entry.path, &entry.cwd, entry.mode, bytes)
                    .with_context(|| format!("Could not restore {display}"))?;
                format!("Restored {display}")
            }
            Before::Missing => {
                let removed = if entry.mode == Mode::Off {
                    fs::remove_file(&entry.path)
                } else {
                    remove_created(&entry.path, &entry.cwd)
                };
                match removed {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("Could not remove {display}")),
                }
                // Only remove parents absent at snapshot time, and only if
                // their real location is strictly inside the workspace.
                if let Ok(root) = entry.cwd.canonicalize() {
                    for dir in &entry.missing_dirs {
                        let Ok(real) = dir.canonicalize() else { break };
                        if real == root || !real.starts_with(&root) || fs::remove_dir(dir).is_err()
                        {
                            break;
                        }
                    }
                }
                format!("Removed new file {display}")
            }
            Before::Unavailable(reason) => {
                let message = format!("Cannot undo {display}: {reason}.");
                self.entries.pop_back();
                anyhow::bail!(message);
            }
        };
        self.entries.pop_back();
        Ok(message)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The files this log holds snapshots of (absolute, each once): the
    /// files the calls it records changed.
    pub fn paths(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for e in &self.entries {
            if !out.contains(&e.path) {
                out.push(e.path.clone());
            }
        }
        out
    }
}

/// Put `bytes` back without truncating in place. Sandboxed restores use the
/// same symlink rules as `write_file`: in-root links may be followed, links
/// that leave the root are refused. Unsandboxed restores follow a final symlink.
fn remove_created(path: &Path, cwd: &Path) -> std::io::Result<()> {
    if let Some(text) = path.to_str() {
        if let Some(rel) = crate::tools::safeio::relative_under(cwd, text) {
            return crate::tools::safeio::remove_beneath(cwd, &rel);
        }
    }
    // Outside the workspace there is no root to confine the removal to.
    // Parent cleanup still refuses directories that are not inside cwd.
    fs::remove_file(path)
}

fn restore_bytes(path: &Path, cwd: &Path, mode: Mode, bytes: &[u8]) -> std::io::Result<()> {
    if mode == Mode::Off {
        return crate::tools::safeio::write_atomic(path, bytes);
    }
    if let Some(text) = path.to_str() {
        if let Some(rel) = crate::tools::safeio::relative_under(cwd, text) {
            return crate::tools::safeio::write_beneath(cwd, &rel, bytes);
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let Some(name) = path.file_name() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    };
    crate::tools::safeio::write_beneath(parent, Path::new(name), bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    fn fifo_snapshots_are_unavailable_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("pipe");
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let root = dir.path().to_path_buf();
        let arg = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut log = UndoLog::default();
            log.snapshot(&root, Mode::WorkspaceWrite, &[arg]);
            tx.send(log).unwrap();
        });
        let mut log = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("snapshotting a FIFO blocked");
        let err = log.undo().unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn undo_edit_restores_bytes_even_after_external_changes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, [0, 255, 42]).unwrap();
        let mut log = UndoLog::default();
        log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::from("file")]);
        fs::write(&path, "external change").unwrap();
        assert_eq!(log.undo().unwrap(), "Restored file");
        assert_eq!(fs::read(path).unwrap(), [0, 255, 42]);
        assert!(log.is_empty());
        assert_eq!(log.undo().unwrap_err().to_string(), "Nothing to undo.");
    }

    #[test]
    fn new_file_removes_created_parents_only() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("existing")).unwrap();
        let path = dir.path().join("existing/new/nested/file");
        let mut log = UndoLog::default();
        log.snapshot(
            dir.path(),
            Mode::WorkspaceWrite,
            std::slice::from_ref(&path),
        );
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "new").unwrap();
        assert_eq!(
            log.undo().unwrap(),
            "Removed new file existing/new/nested/file"
        );
        assert!(!dir.path().join("existing/new").exists());
        assert!(dir.path().join("existing").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn undo_does_not_delete_through_a_replaced_directory() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let victim = outside.path().join("file");
        fs::write(&victim, "keep").unwrap();
        let mut log = UndoLog::default();
        log.snapshot(
            dir.path(),
            Mode::WorkspaceWrite,
            &[PathBuf::from("sub/file")],
        );
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/file"), "new").unwrap();
        fs::remove_dir_all(dir.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("sub")).unwrap();
        let err = log.undo().unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink")
                || format!("{err:#}").contains("Could not remove"),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[test]
    fn lifo_and_discard() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        let mut log = UndoLog::default();
        for content in ["first", "second", "third"] {
            log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::from("file")]);
            fs::write(&path, content).unwrap();
        }
        log.discard_last();
        assert_eq!(log.len(), 2);
        log.undo().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        log.undo().unwrap();
        assert!(!path.exists());
        log.discard_last();
        assert!(log.is_empty());
    }

    #[test]
    fn bounded_history_drops_oldest() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file");
        let mut log = UndoLog::default();
        fs::write(&path, "0").unwrap();
        for i in 1..=101 {
            log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::from("file")]);
            fs::write(&path, i.to_string()).unwrap();
        }
        assert_eq!(log.len(), MAX_ENTRIES);
        for _ in 0..MAX_ENTRIES {
            log.undo().unwrap();
        }
        assert_eq!(fs::read_to_string(path).unwrap(), "1");
    }

    #[test]
    fn byte_limit_and_unavailable_entry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("large");
        File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64)
            .unwrap();
        let mut log = UndoLog::default();
        log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::from("large")]);
        fs::write(&path, "small").unwrap();
        log.undo().unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_BYTES as u64);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::from("large")]);
        fs::write(&path, "replacement").unwrap();
        assert!(log.undo().unwrap_err().to_string().contains("10 MB"));
        assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
        assert!(log.is_empty());
    }

    #[test]
    fn ignores_empty_paths() {
        let dir = tempdir().unwrap();
        let mut log = UndoLog::default();
        log.snapshot(dir.path(), Mode::WorkspaceWrite, &[]);
        log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::new()]);
        assert!(log.is_empty());
    }

    #[test]
    fn keeps_nonempty_parents_and_parents_outside_cwd() {
        let dir = tempdir().unwrap();
        let cwd = dir.path().join("workspace");
        fs::create_dir(&cwd).unwrap();
        let mut log = UndoLog::default();
        for relative in ["new/file", "../outside/file"] {
            let path = cwd.join(relative);
            log.snapshot(&cwd, Mode::WorkspaceWrite, &[PathBuf::from(relative)]);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "new").unwrap();
            fs::write(path.parent().unwrap().join("keep"), "keep").unwrap();
            log.undo().unwrap();
            assert!(path.parent().unwrap().is_dir());
        }
        let path = dir.path().join("new-outside/another");
        log.snapshot(&cwd, Mode::WorkspaceWrite, std::slice::from_ref(&path));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "new").unwrap();
        log.undo().unwrap();
        assert!(dir.path().join("new-outside").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_undo_does_not_follow_an_escaped_symlink() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let secret = outside.path().join("authorized_keys");
        fs::write(&secret, "secret").unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "original").unwrap();
        let mut log = UndoLog::default();
        log.snapshot(dir.path(), Mode::WorkspaceWrite, &[PathBuf::from("file")]);
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&secret, &path).unwrap();
        let err = log.undo().unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("symlink"), "{text}");
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
        assert_eq!(log.len(), 1);
    }
}
