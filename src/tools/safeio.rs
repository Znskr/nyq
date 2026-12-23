//! Descriptor-relative file IO.
//!
//! On Linux a workspace write walks one component at a time with `openat2`
//! (`RESOLVE_BENEATH` and `RESOLVE_NO_SYMLINKS`). A symlink is resolved from
//! its directory entry and followed only when the target already exists and
//! stays inside the root. A symlink that escapes the root, and creation
//! through a dangling link, are rejected. The walk does not use `/proc`.
//! `RESOLVE_BENEATH` has no equivalent on macOS or other Unix, so those
//! platforms keep `openat` + `O_NOFOLLOW` and refuse every symlink. Windows
//! refuses symlinks/reparse points, pins traversed directories without delete
//! sharing, and verifies their final paths beneath the workspace root. A small
//! residual race remains for sibling reparse swaps that do not require deleting
//! a pinned directory; Windows has no exact `openat2` equivalent. Bytes land in a temporary file in
//! the destination directory and replace the target only after they are synced.
//! An existing target keeps its permission bits and owner.
//!
//! Private files and no-symlink reads take absolute paths. On Unix their
//! trusted prefix (see [`private_dir_and_name`]) is resolved first: the
//! spelling of `$HOME` or the temp directory, and root-owned links at `/`
//! such as macOS `/var -> private/var`. No symlink is followed below it.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Read at most `max + 1` bytes of a regular file.
///
/// Callers treat a longer buffer as "over the limit". Devices and other
/// non-regular files are rejected before any read, so `/dev/zero` cannot grow
/// without bound.
pub fn read_capped(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    crate::winpath::validate_path(path)?;
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    Ok(buf)
}

/// `user_path` relative to `root` after resolving `.` and `..`, or None when
/// it escapes `root`.
pub fn relative_under(root: &Path, user_path: &str) -> Option<PathBuf> {
    let root = normalize(root);
    let full = if Path::new(user_path).is_absolute() {
        normalize(Path::new(user_path))
    } else {
        normalize(&root.join(user_path))
    };
    let rel = full.strip_prefix(&root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    Some(rel.to_path_buf())
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::ParentDir) => out.push(".."),
                _ => {}
            },
            other => out.push(other),
        }
    }
    out
}

fn split_rel(rel: &Path) -> io::Result<(Vec<OsString>, OsString)> {
    let mut names = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => {
                #[cfg(windows)]
                crate::winpath::validate_path_text(&s.to_string_lossy())
                    .map_err(io::Error::other)?;
                names.push(s.to_os_string());
            }
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path escapes the sandbox root",
                ));
            }
        }
    }
    let Some(file_name) = names.pop() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    };
    Ok((names, file_name))
}

/// Parent directories of a private file, not including the file itself.
///
/// `FILE_FLAG_OPEN_REPARSE_POINT` applies only to the final component, so each
/// of these spellings is opened on its own. The list is lexical: `.` is
/// skipped and `..` is rejected rather than resolved, because resolving it
/// would hide a reparse point in an earlier component.
#[cfg(any(windows, test))]
fn private_parent_spellings(path: &str) -> Result<Vec<String>, String> {
    let norm = crate::winpath::normalize_spelling(path).map_err(|e| e.to_string())?;
    let (root, rest) = if let Some(unc) = norm.strip_prefix("\\\\") {
        let mut parts = unc.split('\\').filter(|part| !part.is_empty());
        let server = parts
            .next()
            .ok_or_else(|| "UNC path is missing a server".to_string())?;
        let share = parts
            .next()
            .ok_or_else(|| "UNC path is missing a share".to_string())?;
        (format!("\\\\{server}\\{share}"), parts.collect::<Vec<_>>())
    } else if norm.len() >= 3 && norm.as_bytes()[1] == b':' && norm.as_bytes()[2] == b'\\' {
        (
            norm[..3].to_string(),
            norm[3..]
                .split('\\')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>(),
        )
    } else {
        (
            String::new(),
            norm.split('\\')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>(),
        )
    };
    if rest.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut acc = String::new();
    if !root.is_empty() {
        out.push(root.clone());
        acc = if root.ends_with('\\') {
            root
        } else {
            format!("{root}\\")
        };
    }
    for part in &rest[..rest.len() - 1] {
        if *part == "." {
            continue;
        }
        if *part == ".." {
            return Err("private path cannot contain ..".into());
        }
        if acc.is_empty() {
            acc = (*part).to_string();
        } else if acc.ends_with('\\') {
            acc.push_str(part);
        } else {
            acc.push('\\');
            acc.push_str(part);
        }
        out.push(acc.clone());
    }
    Ok(out)
}

/// Open a private Windows file without following a reparse point in the file
/// or in any parent. New files are created with the user-only DACL already
/// installed. `Ok`'s bool is true when this call created the file.
#[cfg(windows)]
fn open_private_windows(
    path: &Path,
    append: bool,
    read: bool,
    create: bool,
    create_new: bool,
) -> io::Result<(File, bool)> {
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, FILE_APPEND_DATA, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_ALWAYS,
        OPEN_EXISTING, WRITE_DAC,
    };
    crate::winpath::validate_path(path)?;
    let _parents = ensure_private_ancestors(path)?;
    let mut access = WRITE_DAC;
    let disposition = if create_new {
        access |= FILE_GENERIC_WRITE;
        CREATE_NEW
    } else if append {
        access |= FILE_APPEND_DATA;
        if create {
            OPEN_ALWAYS
        } else {
            OPEN_EXISTING
        }
    } else if create {
        access |= FILE_GENERIC_WRITE;
        OPEN_ALWAYS
    } else {
        access |= FILE_GENERIC_WRITE;
        OPEN_EXISTING
    };
    if read {
        access |= FILE_GENERIC_READ;
    }
    let (file, created) =
        create_private_file(path, access, disposition, disposition != OPEN_EXISTING)?;
    verify_private_windows(&file, path)?;
    Ok((file, created))
}

/// Verify that an opened Windows handle is the requested non-reparse object.
/// The expected path is the lexical spelling. A canonical path would follow
/// ancestor reparse points and then compare a redirected file to itself.
#[cfg(windows)]
fn verify_private_windows(file: &File, path: &Path) -> io::Result<()> {
    if reparse_attributes(file)?
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file is a reparse point",
        ));
    }
    let actual = final_path_by_handle(file)?;
    if windows_path_key(&actual) != windows_path_key(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file final path does not match its requested path",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn reparse_attributes(file: &File) -> io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.dwFileAttributes)
}

/// Open every existing parent without following it, refuse a reparse point,
/// and create a missing parent with the same user-only DACL. The returned
/// handles omit delete sharing so a parent cannot be renamed away while the
/// private file is created.
#[cfg(windows)]
fn ensure_private_ancestors(path: &Path) -> io::Result<Vec<File>> {
    let parents = private_parent_spellings(&path.to_string_lossy()).map_err(io::Error::other)?;
    let mut pins = Vec::with_capacity(parents.len());
    for parent in parents {
        let parent = PathBuf::from(parent);
        match open_private_dir(&parent) {
            Ok(dir) => pins.push(dir),
            Err(err) if err.kind() == io::ErrorKind::NotFound && !is_volume_root(&parent) => {
                create_private_dir(&parent)?;
                pins.push(open_private_dir(&parent)?);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(pins)
}

#[cfg(windows)]
fn is_volume_root(path: &Path) -> bool {
    let text = path.to_string_lossy();
    (text.len() == 3 && text.as_bytes()[1] == b':' && text.as_bytes()[2] == b'\\')
        || (text.starts_with("\\\\") && text.matches('\\').count() == 3)
}

#[cfg(windows)]
fn open_private_dir(path: &Path) -> io::Result<File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a fresh handle we own.
    let file = unsafe { File::from_raw_handle(raw as _) };
    let attrs = reparse_attributes(&file)?;
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private path parent is not a directory",
        ));
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private path parent is a reparse point",
        ));
    }
    let actual = final_path_by_handle(&file)?;
    if windows_path_key(&actual) != windows_path_key(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private path parent was redirected",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let sd = PrivateSecurity::new()?;
    let sa = sd.attributes();
    let rc = unsafe { CreateDirectoryW(wide.as_ptr(), &sa) };
    if rc == 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

/// User-only security descriptor kept alive for the `CreateFileW` /
/// `CreateDirectoryW` call that consumes it.
#[cfg(windows)]
struct PrivateSecurity {
    sd: *mut core::ffi::c_void,
}

#[cfg(windows)]
impl PrivateSecurity {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        let sddl = private_sddl(&current_user_sid()?);
        let wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd = std::ptr::null_mut();
        let rc = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { sd })
    }

    fn attributes(&self) -> windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<windows_sys::Win32::Security::SECURITY_ATTRIBUTES>()
                as u32,
            lpSecurityDescriptor: self.sd,
            bInheritHandle: 0,
        }
    }
}

#[cfg(windows)]
impl Drop for PrivateSecurity {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.sd as _) };
        }
    }
}

/// Create or open `path` with share mode 0. When `secure` is set, the
/// user-only DACL is passed to `CreateFileW` and applies to a file this call
/// creates, so the file never exists under the inherited ACL.
#[cfg(windows)]
fn create_private_file(
    path: &Path,
    access: u32,
    disposition: u32,
    secure: bool,
) -> io::Result<(File, bool)> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let security = if secure {
        Some(PrivateSecurity::new()?)
    } else {
        None
    };
    let sa = security.as_ref().map(PrivateSecurity::attributes);
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            0,
            sa.as_ref()
                .map(|sa| sa as *const _)
                .unwrap_or(std::ptr::null()),
            disposition,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let created =
        std::io::Error::last_os_error().raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32);
    // SAFETY: CreateFileW returned a fresh handle we own.
    let file = unsafe { File::from_raw_handle(raw as _) };
    Ok((file, created))
}

/// Refuse to publish a private file onto a reparse point.
#[cfg(windows)]
fn reject_reparse_destination(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, OPEN_EXISTING};
    match create_private_file(path, FILE_GENERIC_READ, OPEN_EXISTING, false) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok((file, _)) => verify_private_windows(&file, path),
    }
}

#[cfg(any(windows, test))]
fn private_sddl(user_sid: &str) -> String {
    // D:P protects the DACL from inheritance. The only allow entries are the
    // exact current-user SID and the well-known SYSTEM SID (SY).
    format!("D:P(A;;FA;;;{user_sid})(A;;FA;;;SY)")
}

/// Resolve the current access token's user SID as SDDL text.
#[cfg(windows)]
fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            let mut len = 0u32;
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u8; len as usize];
            if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
                return Err(io::Error::last_os_error());
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut raw = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut raw) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut chars = 0usize;
            while *raw.add(chars) != 0 {
                chars += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(raw, chars));
            LocalFree(raw as HLOCAL);
            Ok(text)
        })();
        CloseHandle(token);
        result
    }
}

/// Apply the private DACL to an already verified handle. Operating on the
/// handle rather than the path prevents a same-user attacker from swapping or
/// redirecting the pathname between verification and ACL installation.
#[cfg(windows)]
fn set_private_dacl(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetSecurityInfo, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };
    let sddl = private_sddl(&current_user_sid()?);
    let wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut sd = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let result = (|| {
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl: *mut ACL = std::ptr::null_mut();
            if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 {
                return Err(io::Error::last_os_error());
            }
            if present == 0 || dacl.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "private security descriptor has no DACL",
                ));
            }
            let rc = SetSecurityInfo(
                file.as_raw_handle() as _,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            );
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(rc as i32))
            }
        })();
        LocalFree(sd);
        result
    }
}

/// Atomically replace a private file (0600) in a private directory (0700 on
/// Unix). The temporary sibling has a random unique name and is opened with
/// `create_new`, so a pre-created or swapped temp file cannot be reused.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let (dir, name) = private_dir_and_name(path, true)?;
        if unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) } < 0 {
            return Err(io::Error::last_os_error());
        }
        write_private_at(&dir, &name, bytes)
    }
    #[cfg(windows)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        // Held across creation and rename so a parent cannot be swapped for a
        // junction between those steps. The file itself is created with its
        // user-only DACL; nothing is applied after the handle exists.
        let pins = ensure_private_ancestors(path)?;
        let tmp = parent.join(format!(".nyq-private-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let (mut file, _) = open_private_windows(&tmp, false, false, false, true)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            reject_reparse_destination(path)?;
            rename_over(&tmp, path)?;
            sync_dir(parent)
        })();
        drop(pins);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
    #[cfg(not(any(unix, windows)))]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        builder.create(parent)?;

        let tmp = parent.join(format!(".nyq-private-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            let mut file = opts.open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            rename_over(&tmp, path)?;
            sync_dir(parent)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}

/// Create a private file once, with `create_new` semantics and mode 0600.
///
/// Returns `false` when the final path already exists; the existing file is
/// never truncated or replaced. Unix parent components are pinned and symlinks
/// are refused just like [`write_private_atomic`].
pub fn create_private_new(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    #[cfg(unix)]
    {
        let (dir, name) = private_dir_and_name(path, true)?;
        create_private_at(&dir, &name, bytes)
    }
    #[cfg(windows)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let (mut file, _) = match open_private_windows(path, false, false, false, true) {
            Ok(opened) => opened,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e),
        };
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        sync_dir(parent)?;
        Ok(true)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        create_missing_private_dir(parent)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut file = match opts.open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e),
        };
        file.write_all(bytes)?;
        file.sync_all()?;
        sync_dir(parent)?;
        Ok(true)
    }
}

#[cfg(unix)]
fn create_private_at(dir: &File, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags, 0o600) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists || err.raw_os_error() == Some(libc::EEXIST) {
            return Ok(false);
        }
        return Err(err);
    }
    // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = result {
        let _ = unlink_at(dir, &c);
        return Err(e);
    }
    let _ = dir.sync_all();
    Ok(true)
}

#[cfg(unix)]
fn mkdir_private_at(parent: &File, name: &std::ffi::OsStr) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o700) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::AlreadyExists {
        open_subdir(parent, name).map(|_| ())
    } else {
        Err(err)
    }
}

/// Split `path` into a pinned parent directory and final name.
///
/// The trust boundary is the *trusted prefix*: the spelling of a base
/// directory established by the environment rather than by a project
/// (`$HOME` and the system temp directory), and the entries of a root-owned
/// filesystem root (`/var -> private/var`, `/tmp`, `/etc` on macOS; merged
/// `/usr` links or `/home -> var/home` on Linux). Symlinks there are chosen by
/// the administrator or the user's own login environment, so they are
/// resolved. Every component below the trusted prefix is opened one at a
/// time with `O_NOFOLLOW|O_DIRECTORY` (or `openat2` on Linux), relative to the
/// pinned descriptor of the one above it, and a symlink there is refused.
#[cfg(unix)]
fn private_dir_and_name(path: &Path, create: bool) -> io::Result<(File, OsString)> {
    let path = if path.is_absolute() {
        normalize(path)
    } else {
        normalize(&std::env::current_dir()?.join(path))
    };
    walk_to_parent(&path, create, 0)
}

/// Links at the filesystem root followed while resolving one path.
#[cfg(unix)]
const MAX_ROOT_LINKS: usize = 40;

#[cfg(unix)]
fn walk_to_parent(path: &Path, create: bool, hops: usize) -> io::Result<(File, OsString)> {
    let (mut current, names, mut at_fs_root) = match open_trusted_anchor(path) {
        Some((dir, rest)) => (dir, rest, false),
        None => (open_fs_root()?, absolute_names(path)?, true),
    };
    let Some((file_name, dirs)) = names.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    };
    for (index, name) in dirs.iter().enumerate() {
        match open_subdir(&current, name) {
            Ok(dir) => current = dir,
            Err(e) if at_fs_root && is_symlink_at(&current, name) && root_only(&current)? => {
                // An entry of a root-owned `/` that only root can change.
                // Resolve it and walk the result from `/` again under the
                // same rules; nothing below the root level is followed.
                if hops >= MAX_ROOT_LINKS {
                    return Err(e);
                }
                let mut next = PathBuf::from("/");
                next.push(readlink_at(&current, name)?);
                for rest in &dirs[index + 1..] {
                    next.push(rest);
                }
                next.push(file_name);
                return walk_to_parent(&normalize(&next), create, hops + 1);
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                mkdir_private_at(&current, name)?;
                current = open_subdir(&current, name)?;
            }
            Err(e) => return Err(e),
        }
        at_fs_root = false;
    }
    Ok((current, file_name.clone()))
}

/// The `Normal` components of an absolute, normalized path.
#[cfg(unix)]
fn absolute_names(path: &Path) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for c in path.components() {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => names.push(name.to_os_string()),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsupported path prefix",
                ))
            }
        }
    }
    Ok(names)
}

#[cfg(unix)]
fn open_fs_root() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    opts.open("/")
}

/// Owned by root and not writable by group or others: only root can add,
/// remove or retarget an entry.
#[cfg(unix)]
fn root_only(dir: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let meta = dir.metadata()?;
    Ok(meta.uid() == 0 && meta.mode() & 0o022 == 0)
}

#[cfg(unix)]
fn is_symlink_at(dir: &File, name: &std::ffi::OsStr) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    let Ok(c) = CString::new(name.as_bytes()) else {
        return false;
    };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `c` is NUL-terminated and `st` is large enough for a `stat`.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    // SAFETY: `fstatat` succeeded, so it filled `st`.
    rc == 0 && unsafe { st.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFLNK
}

#[cfg(unix)]
pub(crate) fn readlink_at(dir: &File, name: &std::ffi::OsStr) -> io::Result<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::io::AsRawFd;
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `buf` is writable for `buf.len()` bytes.
    let n = unsafe {
        libc::readlinkat(
            dir.as_raw_fd(),
            c.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    if n >= buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symlink target too long",
        ));
    }
    buf.truncate(n);
    Ok(PathBuf::from(OsString::from_vec(buf)))
}

/// Base directories whose own spelling is trusted: they come from the
/// user's login environment, not from a project.
#[cfg(unix)]
fn trusted_anchors() -> Vec<PathBuf> {
    let mut anchors = vec![std::env::temp_dir()];
    anchors.extend(dirs::home_dir());
    #[cfg(test)]
    TEST_ANCHORS.with(|extra| anchors.extend(extra.borrow().iter().cloned()));
    anchors
        .into_iter()
        .filter(|a| a.is_absolute())
        .map(|a| normalize(&a))
        // `/` itself is not an anchor: its entries follow the root rule.
        .filter(|a| a.components().any(|c| matches!(c, Component::Normal(_))))
        .collect()
}

#[cfg(all(unix, test))]
thread_local! {
    static TEST_ANCHORS: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Open the deepest trusted anchor strictly above `path`: its canonical
/// spelling is resolved once with `realpath`, then opened component by
/// component without following anything, so a link swapped in after the
/// resolution is refused rather than followed. Returns the anchor descriptor
/// and the components of `path` below it.
#[cfg(unix)]
fn open_trusted_anchor(path: &Path) -> Option<(File, Vec<OsString>)> {
    let mut candidates: Vec<PathBuf> = trusted_anchors()
        .into_iter()
        .filter(|a| path.starts_with(a) && path != a)
        .collect();
    candidates.sort_by_key(|a| std::cmp::Reverse(a.components().count()));
    for anchor in candidates {
        let Ok(canon) = fs::canonicalize(&anchor) else {
            continue;
        };
        let Ok(names) = absolute_names(&canon) else {
            continue;
        };
        let Ok(mut dir) = open_fs_root() else {
            return None;
        };
        let mut ok = true;
        for name in &names {
            match open_subdir(&dir, name) {
                Ok(next) => dir = next,
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let Ok(rest) = path.strip_prefix(&anchor) else {
            continue;
        };
        let rest: Vec<OsString> = rest
            .components()
            .filter_map(|c| match c {
                Component::Normal(name) => Some(name.to_os_string()),
                _ => None,
            })
            .collect();
        return Some((dir, rest));
    }
    None
}

#[cfg(unix)]
fn open_append_at(dir: &File, name: &std::ffi::OsStr, read: bool) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let access = if read { libc::O_RDWR } else { libc::O_WRONLY };
    let flags = access | libc::O_CREAT | libc::O_APPEND | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(target_os = "linux")]
    {
        match openat2(
            dir.as_raw_fd(),
            &c,
            flags,
            0o600,
            RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH,
        ) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            other => return map_loop(other),
        }
    }
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags, 0o600) };
    if fd < 0 {
        map_loop(Err(io::Error::last_os_error()))
    } else {
        // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
fn write_private_at(dir: &File, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let tmp = tmp_name();
    let tmp_c = CString::new(tmp.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), tmp_c.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    if let Err(e) = result {
        let _ = unlink_at(dir, &tmp_c);
        return Err(e);
    }
    let dest = CString::new(name.as_bytes()).map_err(|_| {
        let _ = unlink_at(dir, &tmp_c);
        io::Error::new(io::ErrorKind::InvalidInput, "NUL in path")
    })?;
    drop(file);
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            tmp_c.as_ptr(),
            dir.as_raw_fd(),
            dest.as_ptr(),
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        let _ = unlink_at(dir, &tmp_c);
        return Err(err);
    }
    let _ = dir.sync_all();
    Ok(())
}

/// Open an existing file without creating it and without following a symlink
/// in any path component. `write` selects read-write; otherwise the file is
/// read-only.
pub fn open_read_private(path: &Path, write: bool) -> io::Result<File> {
    #[cfg(unix)]
    {
        let (dir, name) = private_dir_and_name(path, false)?;
        open_existing_at(&dir, &name, write)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING,
        };
        crate::winpath::validate_path(path)?;
        let _parents = ensure_private_ancestors(path)?;
        let mut access = FILE_GENERIC_READ;
        if write {
            access |= FILE_GENERIC_WRITE;
        }
        let (file, _) = create_private_file(path, access, OPEN_EXISTING, false)?;
        verify_private_windows(&file, path)?;
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut opts = OpenOptions::new();
        opts.read(true);
        if write {
            opts.write(true);
        }
        opts.open(path)
    }
}

#[cfg(unix)]
fn open_existing_at(dir: &File, name: &std::ffi::OsStr, write: bool) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let access = if write { libc::O_RDWR } else { libc::O_RDONLY };
    let flags = access | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(target_os = "linux")]
    {
        match openat2(
            dir.as_raw_fd(),
            &c,
            flags,
            0,
            RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH,
        ) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            other => return map_loop(other),
        }
    }
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags, 0) };
    if fd < 0 {
        map_loop(Err(io::Error::last_os_error()))
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

/// Open `path` for appending. On Unix the file ends up mode 0600 even when it
/// already existed (creation mode alone does not change an existing file),
/// missing parent directories are created mode 0700, and a final symlink is
/// refused so the mode cannot be applied to a different file.
pub fn open_append_private(path: &Path, read: bool) -> io::Result<File> {
    #[cfg(unix)]
    {
        let (dir, name) = private_dir_and_name(path, true)?;
        let file = open_append_at(&dir, &name, read)?;
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(windows)]
    {
        let (file, created) = open_private_windows(path, true, read, true, false)?;
        // A file this call created already has the user-only DACL from
        // CreateFileW. An existing file still needs that DACL installed.
        if !created {
            set_private_dacl(&file)?;
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            create_missing_private_dir(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        if read {
            opts.read(true);
        }
        let file = opts.open(path)?;
        Ok(file)
    }
}

/// Create `dir` and any missing ancestors at mode 0700. An existing directory
/// is left alone, so a log under `/tmp` does not tighten `/tmp` itself.
#[cfg(not(any(unix, windows)))]
fn create_missing_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.exists() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        create_missing_private_dir(parent)?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// Make a rename in `dir` durable: without it, a power loss can leave the
/// directory pointing at the old file (or none) although the data was synced.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Replace `path`, following a final symlink that already resolves (unsandboxed
/// edits). Creation through a dangling symlink is refused. The previous
/// contents stay intact until the new bytes are durable.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::winpath::validate_path(path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let target = follow_final(path)?;
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let Some(name) = target.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    };
    replace_in_dir(parent, name, bytes)
}

fn follow_final(path: &Path) -> io::Result<PathBuf> {
    follow_final_depth(path, 0)
}

fn follow_final_depth(path: &Path, depth: usize) -> io::Result<PathBuf> {
    if depth > 40 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many symlinks",
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let link = fs::read_link(path)?;
            let target = if link.is_absolute() {
                link
            } else {
                path.parent().unwrap_or(Path::new(".")).join(link)
            };
            if matches!(fs::symlink_metadata(&target), Err(e) if e.kind() == io::ErrorKind::NotFound)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to create through a dangling symlink",
                ));
            }
            follow_final_depth(&target, depth + 1)
        }
        Ok(_) => Ok(path.to_path_buf()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let Some(name) = path.file_name() else {
                return Ok(path.to_path_buf());
            };
            match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => {
                    Ok(crate::winpath::canonicalize(parent)
                        .unwrap_or_else(|_| parent.to_path_buf())
                        .join(name))
                }
                _ => Ok(path.to_path_buf()),
            }
        }
        Err(e) => Err(e),
    }
}

fn tmp_name() -> String {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tick = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(".nyq-{}-{tick}-{n}.tmp", std::process::id())
}

/// Create `rel` underneath `root`, refusing every symlink in the path and
/// failing if the final directory entry already exists. On Unix the new file
/// is linked into place only after its bytes are synced, so a crash cannot
/// leave a partial final file behind.
pub fn create_beneath(root: &Path, rel: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        let (dir, name) = descend(root, rel, true)?;
        create_at(&dir, &name, bytes)
    }
    #[cfg(not(unix))]
    {
        let (parent, name, pins) = walk_beneath_pinned(root, rel, true)?;
        let out = create_in_dir(&parent, &name, bytes);
        drop(pins);
        out
    }
}

/// Create `path` without following a final symlink, for an unsandboxed write
/// whose spelling is allowed to be anywhere. Missing parents are created.
pub fn create_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::winpath::validate_path(path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let Some(name) = path.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    };
    create_in_dir(parent, name, bytes)
}

/// Write `rel` underneath `root`.
///
/// Linux follows symlinks that resolve inside `root` and rejects the rest.
/// Other Unix platforms and Windows refuse every symlink; see the module docs.
pub fn write_beneath(root: &Path, rel: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        match write_resolving(root, rel, bytes) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            Err(e) => return Err(explain_beneath(e)),
            Ok(()) => return Ok(()),
        }
    }
    #[cfg(unix)]
    {
        let (dir, name) = descend(root, rel, true)?;
        match open_read(&dir, &name) {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "not a regular file",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        replace_at(&dir, &name, bytes)
    }
    #[cfg(not(unix))]
    {
        let (parent, name, pins) = walk_beneath_pinned(root, rel, true)?;
        if let Ok(meta) = fs::symlink_metadata(parent.join(&name)) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ));
            }
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
        }
        let out = replace_in_dir(&parent, &name, bytes);
        drop(pins);
        out
    }
}

/// Remove `rel` underneath `root` without following a symlink that leaves it.
///
/// `NotFound` means the file is already gone. A symlink is removed only when
/// it is the final component; intermediate links are followed when they stay
/// inside `root` and rejected otherwise, matching [`write_beneath`].
pub fn remove_beneath(root: &Path, rel: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        match remove_at(root, rel) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            Err(e) => return Err(explain_beneath(e)),
            Ok(()) => return Ok(()),
        }
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let (dir, name) = descend(root, rel, false)?;
        let c = CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        unlink_at(&dir, &c)
    }
    #[cfg(not(unix))]
    {
        let (parent, name) = walk_beneath(root, rel, false)?;
        fs::remove_file(parent.join(name))
    }
}

/// Open a regular file underneath `root` for reading. Symlink policy matches
/// [`read_beneath`]; the returned descriptor is the exact opened file.
pub fn open_read_beneath(root: &Path, rel: &Path) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        match open_read_resolving(root, rel) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            Err(e) => return Err(explain_beneath(e)),
            Ok(file) => return Ok(file),
        }
    }
    #[cfg(unix)]
    {
        let (dir, name) = descend(root, rel, false)?;
        open_read(&dir, &name)
    }
    #[cfg(not(unix))]
    {
        let (parent, name) = walk_beneath(root, rel, false)?;
        let path = parent.join(name);
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow a symlink",
            ));
        }
        open_read_no_symlinks(&path)
    }
}

/// Replace `to` with `from`, including when `to` already exists.
#[cfg(not(unix))]
fn rename_over(from: &Path, to: &Path) -> io::Result<()> {
    crate::winpath::validate_path(from)?;
    crate::winpath::validate_path(to)?;
    replace_existing(from, to)
}

/// Read a regular file underneath `root`. Symlink policy matches [`write_beneath`].
pub fn read_beneath(root: &Path, rel: &Path, max: u64) -> io::Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        match read_resolving(root, rel, max) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            Err(e) => return Err(explain_beneath(e)),
            Ok(buf) => return Ok(buf),
        }
    }
    #[cfg(unix)]
    {
        let (dir, name) = descend(root, rel, false)?;
        let file = open_read(&dir, &name)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let mut buf = Vec::new();
        file.take(max.saturating_add(1)).read_to_end(&mut buf)?;
        Ok(buf)
    }
    #[cfg(not(unix))]
    {
        let (parent, name) = walk_beneath(root, rel, false)?;
        let path = parent.join(name);
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow a symlink",
            ));
        }
        read_capped(&path, max)
    }
}

#[cfg(any(windows, test))]
fn windows_path_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    crate::winpath::comparison_key(&text).unwrap_or_else(|_| {
        let mut s = text.replace('/', "\\").to_lowercase();
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
        s
    })
}

#[cfg(any(windows, test))]
fn windows_inside(root_key: &str, path_key: &str) -> bool {
    path_key == root_key
        || path_key
            .strip_prefix(root_key)
            .is_some_and(|rest| rest.starts_with('\\'))
}

#[cfg(windows)]
fn final_path_by_handle(file: &File) -> io::Result<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut len = 512u32;
    loop {
        let mut buf = vec![0u16; len as usize];
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle() as _, buf.as_mut_ptr(), len, 0)
        };
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < len {
            buf.truncate(n as usize);
            return Ok(PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        len = n.saturating_add(1);
    }
}

/// Open a directory and pin the object against rename/delete for the write.
/// `FILE_SHARE_DELETE` is intentionally absent. The handle is opened as a
/// reparse point and then rejected if it is one, so a directory swapped for a
/// junction cannot silently redirect the walk. Its final path must remain
/// beneath the canonical workspace root.
#[cfg(windows)]
fn open_windows_dir(path: &Path, root_key: &str) -> io::Result<File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a fresh handle we own.
    let file = unsafe { File::from_raw_handle(raw as _) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symlink",
        ));
    }
    let final_path = final_path_by_handle(&file)?;
    if !windows_inside(root_key, &windows_path_key(&final_path)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory moved outside the sandbox root",
        ));
    }
    Ok(file)
}

/// Windows directory walk with every traversed directory held open. Keeping
/// the handles across temp-file creation and replacement closes the practical
/// rename/delete swap window; the residual filesystem race is documented in
/// the module docs and manual.
#[cfg(windows)]
fn walk_beneath_pinned(
    root: &Path,
    rel: &Path,
    create: bool,
) -> io::Result<(PathBuf, OsString, Vec<File>)> {
    let mut cur = crate::winpath::canonicalize(root)?;
    cur = crate::winpath::long_path(&cur).unwrap_or(cur);
    let root_key = windows_path_key(&cur);
    let mut pins = vec![open_windows_dir(&cur, &root_key)?];
    let (dirs, file_name) = split_rel(rel)?;
    for name in dirs {
        let next = cur.join(&name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a directory",
                ))
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&next)?;
            }
            Err(e) => return Err(e),
        }
        pins.push(open_windows_dir(&next, &root_key)?);
        cur = next;
    }
    Ok((cur, file_name, pins))
}

#[cfg(not(unix))]
fn walk_beneath(root: &Path, rel: &Path, create: bool) -> io::Result<(PathBuf, OsString)> {
    let mut cur = crate::winpath::canonicalize(root)?;
    let (dirs, file_name) = split_rel(rel)?;
    for name in dirs {
        let next = cur.join(&name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ));
            }
            Ok(meta) if meta.is_dir() => cur = next,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a directory",
                ))
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&next)?;
                let meta = fs::symlink_metadata(&next)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                }
                cur = next;
            }
            Err(e) => return Err(e),
        }
    }
    Ok((cur, file_name))
}

fn replace_in_dir(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = open_directory(dir)?;
        replace_at(&parent, name, bytes)
    }
    #[cfg(not(unix))]
    {
        let dest = dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ));
            }
        }
        let was_readonly = fs::symlink_metadata(&dest)
            .ok()
            .is_some_and(|m| m.permissions().readonly());
        if was_readonly {
            let mut perms = fs::metadata(&dest)?.permissions();
            // Windows only: lift the read-only attribute so the rename can replace it.
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(&dest, perms)?;
        }
        let tmp = dir.join(tmp_name());
        let write_tmp = (|| {
            {
                let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
                file.write_all(bytes)?;
                file.sync_all()?;
            }
            if was_readonly {
                let mut perms = fs::metadata(&tmp)?.permissions();
                perms.set_readonly(true);
                fs::set_permissions(&tmp, perms)?;
            }
            rename_over(&tmp, &dest)
        })();
        if let Err(e) = write_tmp {
            let _ = fs::remove_file(&tmp);
            if was_readonly {
                if let Ok(meta) = fs::symlink_metadata(&dest) {
                    let mut perms = meta.permissions();
                    perms.set_readonly(true);
                    let _ = fs::set_permissions(&dest, perms);
                }
            }
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(not(unix))]
fn replace_existing(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let rc = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if rc == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn descend(root: &Path, rel: &Path, create: bool) -> io::Result<(File, OsString)> {
    let (dirs, file_name) = split_rel(rel)?;
    let mut current = open_directory(root)?;
    for name in dirs {
        match open_subdir(&current, &name) {
            Ok(dir) => current = dir,
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                mkdir_at(&current, &name)?;
                current = open_subdir(&current, &name)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok((current, file_name))
}

#[cfg(unix)]
fn create_at(dir: &File, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let tmp = tmp_name();
    let tmp_c = CString::new(tmp.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), tmp_c.as_ptr(), flags, 0o666) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
    let mut file = unsafe { File::from_raw_fd(fd) };
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = unlink_at(dir, &tmp_c);
        return Err(e);
    }
    drop(file);
    let dest = CString::new(name.as_bytes()).map_err(|_| {
        let _ = unlink_at(dir, &tmp_c);
        io::Error::new(io::ErrorKind::InvalidInput, "NUL in path")
    })?;
    // `linkat` atomically fails when the destination directory entry exists,
    // including a dangling symlink; unlike a direct create it cannot leave a
    // partial destination after a write error or crash.
    let rc = unsafe {
        libc::linkat(
            dir.as_raw_fd(),
            tmp_c.as_ptr(),
            dir.as_raw_fd(),
            dest.as_ptr(),
            0,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        let _ = unlink_at(dir, &tmp_c);
        return Err(err);
    }
    let _ = unlink_at(dir, &tmp_c);
    let _ = dir.sync_all();
    Ok(())
}

#[cfg(unix)]
fn create_in_dir(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
    let parent = open_directory(dir)?;
    create_at(&parent, name, bytes)
}

#[cfg(not(unix))]
fn create_in_dir(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
    let dest = dir.join(name);
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow a symlink",
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(unix)]
fn replace_at(dir: &File, name: &std::ffi::OsStr, bytes: &[u8]) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let tmp = tmp_name();
    let tmp_c = CString::new(tmp.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), tmp_c.as_ptr(), flags, 0o666) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
    let mut file = unsafe { File::from_raw_fd(fd) };
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = unlink_at(dir, &tmp_c);
        return Err(e);
    }
    let dest = CString::new(name.as_bytes()).map_err(|_| {
        let _ = unlink_at(dir, &tmp_c);
        io::Error::new(io::ErrorKind::InvalidInput, "NUL in path")
    })?;
    if let Err(e) = copy_owner_mode(dir, &dest, &file) {
        let _ = unlink_at(dir, &tmp_c);
        return Err(e);
    }
    if let Err(e) = file.sync_all() {
        let _ = unlink_at(dir, &tmp_c);
        return Err(e);
    }
    drop(file);
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            tmp_c.as_ptr(),
            dir.as_raw_fd(),
            dest.as_ptr(),
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        let _ = unlink_at(dir, &tmp_c);
        return Err(err);
    }
    let _ = dir.sync_all();
    Ok(())
}

#[cfg(unix)]
fn copy_owner_mode(dir: &File, dest: &std::ffi::CStr, file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `stat` buffer and `dest` is NUL-terminated.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            dest.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    let fd = file.as_raw_fd();
    // Owner first: on Linux `fchown` clears setuid/setgid even when the ids
    // do not change, so the mode has to be applied afterwards.
    // SAFETY: `fd` is the temporary file just written in this directory.
    // EPERM means the caller cannot adopt the original owner.
    let rc = unsafe { libc::fchown(fd, st.st_uid, st.st_gid) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return Err(err);
        }
    }
    if unsafe { libc::fchmod(fd, (st.st_mode & 0o7777) as libc::mode_t) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn unlink_at(dir: &File, name: &std::ffi::CStr) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let canon = crate::winpath::canonicalize(path)?;
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    opts.open(canon)
}

#[cfg(unix)]
pub(crate) fn open_subdir(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    #[cfg(target_os = "linux")]
    {
        match openat2(
            parent.as_raw_fd(),
            &c,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
            RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH,
        ) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            other => return map_loop(other),
        }
    }
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        // macOS reports a symlink opened with `O_NOFOLLOW|O_DIRECTORY` as
        // ENOTDIR; name the real reason.
        if err.raw_os_error() == Some(libc::ENOTDIR) && is_symlink_at(parent, name) {
            return Err(symlink_refused());
        }
        map_loop(Err(err))
    } else {
        // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
pub(crate) fn open_read(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    #[cfg(target_os = "linux")]
    {
        match openat2(
            parent.as_raw_fd(),
            &c,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0,
            RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH,
        ) {
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            other => return map_loop(other),
        }
    }
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c.as_ptr(),
            // Non-blocking like the `openat2` path, so opening a FIFO
            // without a writer returns and the caller can reject it.
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        map_loop(Err(io::Error::last_os_error()))
    } else {
        // SAFETY: `openat` succeeded and returned a fresh descriptor we own.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "linux")]
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
#[cfg(target_os = "linux")]
const RESOLVE_BENEATH: u64 = 0x08;

#[cfg(all(unix, target_os = "linux"))]
fn openat2(
    dirfd: i32,
    path: &std::ffi::CStr,
    flags: i32,
    mode: u32,
    resolve: u64,
) -> io::Result<File> {
    use std::os::unix::io::FromRawFd;
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: u64::from(flags as u32),
        mode: u64::from(mode),
        resolve,
    };
    // SAFETY: `how` is a valid `open_how` and outlives the syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dirfd,
            path.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        let fd = std::os::unix::io::RawFd::try_from(fd)
            .map_err(|_| io::Error::other("bad file descriptor"))?;
        // SAFETY: the syscall returned a new descriptor we own.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
pub(crate) fn open_read_no_symlinks(path: &Path) -> io::Result<File> {
    crate::winpath::validate_path(path)?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let absolute = normalize(&absolute);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(absolute.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        match openat2(
            libc::AT_FDCWD,
            &c,
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0,
            RESOLVE_NO_SYMLINKS,
        ) {
            // A symlink anywhere refuses the fast path; the walk below
            // still resolves a trusted prefix and refuses the rest.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::ELOOP)) => {}
            other => return map_loop(other),
        }
    }
    let (dir, name) = walk_to_parent(&absolute, false, 0)?;
    open_read(&dir, &name)
}

#[cfg(windows)]
pub(crate) fn open_read_no_symlinks(path: &Path) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, OPEN_EXISTING};

    crate::winpath::validate_path(path)?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parents =
        private_parent_spellings(&absolute.to_string_lossy()).map_err(io::Error::other)?;
    let mut pins = Vec::with_capacity(parents.len());
    for parent in parents {
        pins.push(open_private_dir(Path::new(&parent))?);
    }
    let (file, _) = create_private_file(&absolute, FILE_GENERIC_READ, OPEN_EXISTING, false)?;
    verify_private_windows(&file, &absolute)?;
    drop(pins);
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn open_read_no_symlinks(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn mkdir_at(parent: &File, name: &std::ffi::OsStr) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o777) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::AlreadyExists {
        open_subdir(parent, name).map(|_| ())
    } else {
        Err(err)
    }
}

#[cfg(target_os = "linux")]
fn explain_beneath(err: io::Error) -> io::Error {
    if err.raw_os_error() == Some(libc::ENOSYS) {
        return err;
    }
    match err.raw_os_error() {
        Some(libc::EXDEV) | Some(libc::ELOOP) => {
            io::Error::new(io::ErrorKind::InvalidInput, "refusing to follow a symlink")
        }
        _ => err,
    }
}

#[cfg(target_os = "linux")]
fn is_enoent(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ENOENT)
}

#[cfg(target_os = "linux")]
fn rel_cstr(rel: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = Vec::new();
    let mut first = true;
    for c in rel.components() {
        match c {
            Component::Normal(s) => {
                if !first {
                    bytes.push(b'/');
                }
                first = false;
                bytes.extend_from_slice(s.as_bytes());
            }
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path escapes the sandbox root",
                ))
            }
        }
    }
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    }
    std::ffi::CString::new(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

#[cfg(target_os = "linux")]
fn open_raw(dir: &File, path: &std::ffi::CStr, flags: i32) -> io::Result<File> {
    use std::os::unix::io::AsRawFd;
    openat2(dir.as_raw_fd(), path, flags, 0, RESOLVE_BENEATH)
}

/// `RESOLVE_BENEATH` rejects every absolute symlink, even one whose target
/// stays inside `root`. When that happens, keep the write only if the
/// canonical path is still under `root`, and retry against that real path.
#[cfg(target_os = "linux")]
fn resolved_rel(root: &Path, rel: &Path) -> io::Result<PathBuf> {
    let root_real = crate::winpath::canonicalize(root)?;
    let full = root.join(rel);
    let mut rest = Vec::new();
    let mut cur = full.as_path();
    loop {
        match crate::winpath::canonicalize(cur) {
            Ok(real) => {
                if !real.starts_with(&root_real) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                }
                let mut out = real
                    .strip_prefix(&root_real)
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                for name in rest.iter().rev() {
                    out.push(name);
                }
                if out.as_os_str().is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                }
                return Ok(out);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                };
                rest.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) if parent != cur => cur = parent,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "refusing to follow a symlink",
                        ))
                    }
                }
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ))
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn open_read_resolving(root: &Path, rel: &Path) -> io::Result<File> {
    match open_read_at(root, rel) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            open_read_at(root, &resolved_rel(root, rel)?)
        }
        other => other,
    }
}

#[cfg(target_os = "linux")]
fn read_resolving(root: &Path, rel: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = open_read_resolving(root, rel)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(target_os = "linux")]
fn open_read_at(root: &Path, rel: &Path) -> io::Result<File> {
    let root_fd = open_directory(root)?;
    let path = rel_cstr(rel)?;
    open_raw(&root_fd, &path, libc::O_RDONLY | libc::O_CLOEXEC)
}

#[cfg(target_os = "linux")]
fn write_resolving(root: &Path, rel: &Path, bytes: &[u8]) -> io::Result<()> {
    match write_at(root, rel, bytes) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            write_at(root, &resolved_rel(root, rel)?, bytes)
        }
        other => other,
    }
}

#[cfg(target_os = "linux")]
fn write_at(root: &Path, rel: &Path, bytes: &[u8]) -> io::Result<()> {
    let root_fd = open_directory(root)?;
    let parts = path_parts(rel);
    if parts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    }
    write_parts(&root_fd, root, &parts, bytes, 0)
}

#[cfg(target_os = "linux")]
fn remove_at(root: &Path, rel: &Path) -> io::Result<()> {
    let root_fd = open_directory(root)?;
    let parts = path_parts(rel);
    if parts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        ));
    }
    remove_parts(&root_fd, root, &parts, 0)
}

#[cfg(target_os = "linux")]
enum Entry {
    Dir(File),
    File,
    Link(PathBuf),
    Missing,
}

#[cfg(target_os = "linux")]
fn classify(dir: &File, name: &std::ffi::OsStr, want_dir: bool) -> io::Result<Entry> {
    let st = match fstat_at(dir, name, libc::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(e) if is_enoent(&e) => return Ok(Entry::Missing),
        Err(e) => return Err(e),
    };
    let kind = st.st_mode & libc::S_IFMT;
    if kind == libc::S_IFLNK {
        return Ok(Entry::Link(read_link_at(dir, name)?));
    }
    if kind == libc::S_IFDIR {
        if !want_dir {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        return Ok(Entry::Dir(open_subdir(dir, name)?));
    }
    if kind == libc::S_IFREG {
        if want_dir {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a directory",
            ));
        }
        let file = open_read(dir, name)?;
        let opened = fstat_fd(&file)?;
        if opened.st_ino != st.st_ino || opened.st_dev != st.st_dev {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file changed during write",
            ));
        }
        return Ok(Entry::File);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        if want_dir {
            "not a directory"
        } else {
            "not a regular file"
        },
    ))
}

#[cfg(target_os = "linux")]
fn write_parts(
    root_fd: &File,
    root: &Path,
    parts: &[OsString],
    bytes: &[u8],
    depth: u32,
) -> io::Result<()> {
    if depth > 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symlink",
        ));
    }
    let mut current = root_fd.try_clone()?;
    let mut walked = PathBuf::new();
    for (i, name) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match classify(&current, name, !last)? {
            Entry::Missing if !last => {
                mkdir_at(&current, name)?;
                current = open_subdir(&current, name)?;
                walked.push(name);
            }
            Entry::Missing => return replace_at(&current, name, bytes),
            Entry::Dir(dir) => {
                current = dir;
                walked.push(name);
            }
            Entry::File => return replace_at(&current, name, bytes),
            Entry::Link(target) => {
                let rest = &parts[i + 1..];
                let next = retarget(root, &walked, &target, rest)?;
                if rest.is_empty() && resolved_missing(root, &next) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to create through a dangling symlink",
                    ));
                }
                return write_parts(root_fd, root, &next, bytes, depth + 1);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "missing file name",
    ))
}

#[cfg(target_os = "linux")]
fn remove_parts(root_fd: &File, root: &Path, parts: &[OsString], depth: u32) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    if depth > 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symlink",
        ));
    }
    let mut current = root_fd.try_clone()?;
    let mut walked = PathBuf::new();
    for (i, name) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match classify(&current, name, !last)? {
            Entry::Missing => return Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
            Entry::Dir(dir) => {
                current = dir;
                walked.push(name);
            }
            Entry::File => {
                let c = CString::new(name.as_bytes())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
                return unlink_at(&current, &c);
            }
            Entry::Link(target) => {
                let next = retarget(root, &walked, &target, &parts[i + 1..])?;
                return remove_parts(root_fd, root, &next, depth + 1);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "missing file name",
    ))
}

#[cfg(target_os = "linux")]
fn resolved_missing(root: &Path, parts: &[OsString]) -> bool {
    let path: PathBuf = parts.iter().collect();
    matches!(fs::symlink_metadata(root.join(path)), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

#[cfg(target_os = "linux")]
fn path_parts(path: &Path) -> Vec<OsString> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn retarget(
    root: &Path,
    walked: &Path,
    target: &Path,
    rest: &[OsString],
) -> io::Result<Vec<OsString>> {
    let base = if target.is_absolute() {
        absolute_under(root, target)?
    } else {
        normalize_rel(&walked.join(target))?
    };
    let mut parts = path_parts(&base);
    parts.extend(rest.iter().cloned());
    if parts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symlink",
        ));
    }
    Ok(parts)
}

#[cfg(target_os = "linux")]
fn normalize_rel(path: &Path) -> io::Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ))
            }
        }
    }
    Ok(out)
}

/// Resolve an absolute symlink target that may not exist yet, and keep it
/// only when the existing prefix is inside `root`.
#[cfg(target_os = "linux")]
fn absolute_under(root: &Path, target: &Path) -> io::Result<PathBuf> {
    let root_real = crate::winpath::canonicalize(root)?;
    let mut cur = target.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        match crate::winpath::canonicalize(&cur) {
            Ok(real) => {
                if !real.starts_with(&root_real) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                }
                let mut out = real
                    .strip_prefix(&root_real)
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                for name in suffix.iter().rev() {
                    out.push(name);
                }
                return Ok(out);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "refusing to follow a symlink",
                    ));
                };
                suffix.push(name.to_os_string());
                match cur.parent() {
                    Some(parent) if parent != cur => cur = parent.to_path_buf(),
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "refusing to follow a symlink",
                        ))
                    }
                }
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow a symlink",
                ))
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn read_link_at(dir: &File, name: &std::ffi::OsStr) -> io::Result<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::io::AsRawFd;
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let mut buf = vec![0u8; 256];
    loop {
        // SAFETY: `c` is NUL-terminated and `buf` is writable for `buf.len()` bytes.
        let rc = unsafe {
            libc::readlinkat(
                dir.as_raw_fd(),
                c.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = rc as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(PathBuf::from(std::ffi::OsString::from_vec(buf)));
        }
        if buf.len() >= 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "symlink target too long",
            ));
        }
        buf.resize(buf.len() * 2, 0);
    }
}

#[cfg(target_os = "linux")]
fn fstat_fd(file: &File) -> io::Result<libc::stat> {
    use std::os::unix::io::AsRawFd;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `stat` buffer and `file` is an open descriptor.
    let rc = unsafe { libc::fstat(file.as_raw_fd(), &mut st) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(st)
    }
}

#[cfg(target_os = "linux")]
fn fstat_at(dir: &File, name: &std::ffi::OsStr, flags: i32) -> io::Result<libc::stat> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a valid `stat` buffer and `c` is NUL-terminated.
    let rc = unsafe { libc::fstatat(dir.as_raw_fd(), c.as_ptr(), &mut st, flags) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(st)
    }
}

#[cfg(unix)]
fn map_loop(result: io::Result<File>) -> io::Result<File> {
    match result {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(symlink_refused()),
        other => other,
    }
}

#[cfg(unix)]
fn symlink_refused() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "refusing to follow a symlink")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_write_ignores_the_old_predictable_temp_name() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("private");
        let target = parent.join("secret.json");
        fs::create_dir(&parent).unwrap();
        let predictable = target.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&predictable, b"decoy").unwrap();

        write_private_atomic(&target, b"secret").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"secret");
        assert_eq!(fs::read(&predictable).unwrap(), b"decoy");
        assert!(!fs::read_dir(&parent)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".nyq-private-")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    /// A root-owned link at `/` (merged-`/usr` `/bin -> usr/bin` on Linux,
    /// `/var -> private/var` on macOS) is part of the trusted prefix: files
    /// reached through it open, while the final component is still never
    /// followed.
    #[cfg(unix)]
    #[test]
    fn a_root_level_system_link_is_resolved() {
        use std::os::unix::fs::MetadataExt;
        let root = fs::metadata("/").unwrap();
        if root.uid() != 0 || root.mode() & 0o022 != 0 {
            return;
        }
        let mut found = None;
        for entry in fs::read_dir("/").unwrap().filter_map(Result::ok) {
            let link = entry.path();
            if !fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink())
                || !fs::metadata(&link).is_ok_and(|m| m.is_dir())
            {
                continue;
            }
            let Ok(children) = fs::read_dir(&link) else {
                continue;
            };
            let file = children.filter_map(Result::ok).map(|e| e.path()).find(|p| {
                fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
                    && File::open(p).is_ok()
                    && fs::canonicalize(p.parent().unwrap())
                        .is_ok_and(|real| !real.starts_with(&link))
            });
            if let Some(file) = file {
                found = Some(file);
                break;
            }
        }
        let Some(file) = found else {
            return;
        };
        let opened = open_read_no_symlinks(&file).unwrap_or_else(|e| panic!("{file:?}: {e}"));
        assert!(opened.metadata().unwrap().is_file());
        open_read_private(&file, false).unwrap_or_else(|e| panic!("{file:?}: {e}"));
    }

    /// A temp directory reached through a symlinked parent, as macOS
    /// `/var/folders/.../T` is through `/var`: with that parent as the
    /// trusted anchor, private writes and reads work, and a symlink planted
    /// below the anchor is still refused.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_trusted_prefix_works_but_links_below_it_are_refused() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let linked = dir.path().join("linked");
        symlink(&real, &linked).unwrap();
        let target = linked.join("profile/sessions/auth.json");

        // Without the anchor the link is below the temp directory: refused.
        let err = write_private_atomic(&target, b"secret").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        TEST_ANCHORS.with(|a| a.borrow_mut().push(linked.clone()));
        let result = std::panic::catch_unwind(|| {
            write_private_atomic(&target, b"secret").unwrap();
            assert_eq!(
                fs::read(real.join("profile/sessions/auth.json")).unwrap(),
                b"secret"
            );
            let mut text = String::new();
            open_read_private(&target, false)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, "secret");
            let mut text = String::new();
            open_read_no_symlinks(&target)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, "secret");
            let mut log = open_append_private(&linked.join("profile/trace.log"), false).unwrap();
            log.write_all(b"line\n").unwrap();
            assert!(create_private_new(&linked.join("profile/key"), b"k").unwrap());

            // Below the anchor nothing is followed.
            let elsewhere = dir.path().join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            fs::write(elsewhere.join("x.json"), b"outside").unwrap();
            symlink(&elsewhere, real.join("profile/evil")).unwrap();
            let evil = linked.join("profile/evil/x.json");
            for err in [
                write_private_atomic(&evil, b"secret").unwrap_err(),
                open_append_private(&evil, false).unwrap_err(),
                open_read_private(&evil, false).unwrap_err(),
                open_read_no_symlinks(&evil).unwrap_err(),
            ] {
                assert!(err.to_string().contains("symlink"), "{err}");
            }
            assert_eq!(fs::read(elsewhere.join("x.json")).unwrap(), b"outside");
            symlink(
                real.join("profile/sessions/auth.json"),
                real.join("profile/alias.json"),
            )
            .unwrap();
            assert!(open_read_private(&linked.join("profile/alias.json"), false).is_err());
        });
        TEST_ANCHORS.with(|a| a.borrow_mut().clear());
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_appends_and_writes_refuse_a_symlinked_parent() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        symlink(&real, dir.path().join("logs")).unwrap();

        let append = dir.path().join("logs/trace.log");
        let err = open_append_private(&append, false).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        let write = dir.path().join("logs/auth.json");
        let err = write_private_atomic(&write, b"secret").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(!real.join("trace.log").exists());
        assert!(!real.join("auth.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_refuses_dangling_symlink_chains() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        symlink("second", dir.path().join("first")).unwrap();
        symlink("new/target", dir.path().join("second")).unwrap();
        let err = write_atomic(&dir.path().join("first"), b"created").unwrap_err();
        assert!(err.to_string().contains("dangling symlink"), "{err}");
        assert!(!dir.path().join("new/target").exists());
        assert!(fs::symlink_metadata(dir.path().join("first"))
            .unwrap()
            .file_type()
            .is_symlink());
        symlink("cycle", dir.path().join("cycle")).unwrap();
        assert!(write_atomic(&dir.path().join("cycle"), b"no").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn create_paths_are_exclusive_and_never_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir(&root).unwrap();

        create_beneath(&root, Path::new("new/child.txt"), b"created").unwrap();
        assert_eq!(fs::read(root.join("new/child.txt")).unwrap(), b"created");
        let err = create_beneath(&root, Path::new("new/child.txt"), b"again").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");

        symlink("missing-target", root.join("alias")).unwrap();
        let err = create_beneath(&root, Path::new("alias"), b"nope").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert!(!root.join("missing-target").exists());
        assert!(fs::symlink_metadata(root.join("alias"))
            .unwrap()
            .file_type()
            .is_symlink());

        symlink("new", root.join("parent-alias")).unwrap();
        let err = create_beneath(&root, Path::new("parent-alias/via.txt"), b"nope").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        let outside = dir.path().join("outside.txt");
        create_atomic(&outside, b"outside").unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
        let err = create_atomic(&outside, b"again").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    }

    #[test]
    fn relative_under_rejects_escape() {
        let root = Path::new("/tmp/ws");
        assert_eq!(relative_under(root, "a/b").unwrap(), PathBuf::from("a/b"));
        assert_eq!(
            relative_under(root, "/tmp/ws/a").unwrap(),
            PathBuf::from("a")
        );
        assert_eq!(
            relative_under(root, "sub/../file").unwrap(),
            PathBuf::from("file")
        );
        assert!(relative_under(root, "../etc/passwd").is_none());
        assert!(relative_under(root, "a/../../etc/passwd").is_none());
        assert!(relative_under(root, "/etc/passwd").is_none());
        assert!(relative_under(root, "/tmp/ws").is_none());
    }

    #[test]
    fn capped_read_rejects_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        assert_eq!(
            read_capped(&dir.path().join("a.txt"), 10).unwrap(),
            b"hello"
        );
        #[cfg(unix)]
        if Path::new("/dev/zero").exists() {
            let err = read_capped(Path::new("/dev/zero"), 32).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("regular"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn windows_path_keys_compare_canonical_device_spellings() {
        assert_eq!(windows_path_key(Path::new(r"\\?\C:\Work")), r"c:\work");
        assert!(windows_inside(r"c:\work", r"c:\work\src"));
        assert!(!windows_inside(r"c:\work", r"c:\work2\src"));
    }

    #[test]
    fn write_beneath_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let err = write_beneath(&root, Path::new("link"), b"pwned").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");
        write_beneath(&root, Path::new("nested/file.txt"), b"ok").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("nested/file.txt")).unwrap(),
            "ok"
        );
    }

    #[cfg(unix)]
    #[test]
    fn replace_keeps_permission_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deploy.sh");
        std::fs::write(&file, b"old").unwrap();
        for (mode, body) in [(0o755, &b"new"[..]), (0o600, &b"secret"[..])] {
            let mut perms = std::fs::metadata(&file).unwrap().permissions();
            perms.set_mode(mode);
            std::fs::set_permissions(&file, perms).unwrap();
            write_atomic(&file, body).unwrap();
            let got = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(got, mode, "mode changed after replace");
            assert_eq!(std::fs::read(&file).unwrap(), body);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_beneath_follows_symlinks_inside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("README.md"), "old").unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::os::unix::fs::symlink("../README.md", root.join("docs/README.md")).unwrap();
        write_beneath(&root, Path::new("docs/README.md"), b"new").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("README.md")).unwrap(),
            "new"
        );
        assert!(std::fs::symlink_metadata(root.join("docs/README.md"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            read_beneath(&root, Path::new("docs/README.md"), 100).unwrap(),
            b"new"
        );

        let abs_target = root.join("abs-target.txt");
        std::fs::write(&abs_target, "abs").unwrap();
        std::os::unix::fs::symlink(&abs_target, root.join("abs-link")).unwrap();
        write_beneath(&root, Path::new("abs-link"), b"ABS").unwrap();
        assert_eq!(std::fs::read_to_string(&abs_target).unwrap(), "ABS");
        assert!(std::fs::symlink_metadata(root.join("abs-link"))
            .unwrap()
            .file_type()
            .is_symlink());

        std::fs::create_dir_all(root.join("node_modules/.pnpm/pkg")).unwrap();
        std::fs::create_dir_all(root.join("packages/web/node_modules")).unwrap();
        std::os::unix::fs::symlink(
            "../../../node_modules/.pnpm/pkg",
            root.join("packages/web/node_modules/@acme"),
        )
        .unwrap();
        write_beneath(
            &root,
            Path::new("packages/web/node_modules/@acme/file.txt"),
            b"ok",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("node_modules/.pnpm/pkg/file.txt")).unwrap(),
            "ok"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_beneath_refuses_the_target_of_a_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink("generated/config", root.join("alias")).unwrap();
        let err = write_beneath(&root, Path::new("alias"), b"value").unwrap_err();
        assert!(err.to_string().contains("dangling symlink"), "{err}");
        assert!(std::fs::symlink_metadata(root.join("alias"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!root.join("generated/config").exists());
    }

    #[cfg(unix)]
    #[test]
    fn replace_keeps_setuid_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tool");
        std::fs::write(&file, b"old").unwrap();
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_mode(0o4755);
        std::fs::set_permissions(&file, perms).unwrap();
        write_atomic(&file, b"new").unwrap();
        let got = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_eq!(got, 0o4755, "setuid bit cleared");
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
    }
    #[cfg(test)]
    mod windows_private_tests {
        #[test]
        fn private_sddl_removes_inheritance_and_grants_only_user_and_system() {
            assert_eq!(
                super::private_sddl("S-1-5-21-test"),
                "D:P(A;;FA;;;S-1-5-21-test)(A;;FA;;;SY)"
            );
        }

        #[test]
        fn private_opens_name_every_parent_component() {
            let parents = super::private_parent_spellings(r"C:\Users\me\.nyq\auth.json").unwrap();
            assert_eq!(
                parents,
                [r"C:\", r"C:\Users", r"C:\Users\me", r"C:\Users\me\.nyq"]
            );
            let unc = super::private_parent_spellings(r"\\server\share\a\b\secret.json").unwrap();
            assert_eq!(
                unc,
                [
                    r"\\server\share",
                    r"\\server\share\a",
                    r"\\server\share\a\b"
                ]
            );
            assert!(super::private_parent_spellings(r"dir\file").unwrap() == ["dir"]);
            assert!(
                super::private_parent_spellings(r"C:\a\.\b\file").unwrap()
                    == [r"C:\", r"C:\a", r"C:\a\b"]
            );
            assert!(super::private_parent_spellings(r"C:\a\..\secret").is_err());
            assert!(super::private_parent_spellings(r"C:\CONOUT$\auth.json").is_err());
        }
    }
}
