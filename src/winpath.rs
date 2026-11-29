//! Windows path spelling rules shared by permission checks and file IO.
//!
//! The pure string functions are platform-independent so their tests run in
//! Linux CI. Filesystem-backed shortening resolution is compiled only on
//! Windows.

use std::path::Path;

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowsPathError {
    DosDeviceName,
    AlternateDataStream,
    TrailingDotOrSpace,
    DeviceNamespace,
    VolumeRelative,
    InvalidDrive,
    ControlCharacter,
}

#[cfg(any(windows, test))]
impl std::fmt::Display for WindowsPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DosDeviceName => "DOS device names are not allowed",
            Self::AlternateDataStream => "alternate data streams are not allowed",
            Self::TrailingDotOrSpace => "path components may not end in a dot or space",
            Self::DeviceNamespace => "the Windows device namespace is not allowed",
            Self::VolumeRelative => "volume-relative paths are not allowed",
            Self::InvalidDrive => "invalid Windows drive specification",
            Self::ControlCharacter => "control characters are not allowed in paths",
        })
    }
}

#[cfg(any(windows, test))]
impl std::error::Error for WindowsPathError {}

/// Console and DOS device names, plus the NTFS metadata filenames that
/// `CreateFile` treats as filesystem objects rather than ordinary files.
/// Matching is case-insensitive. A trailing dot or space is not part of the
/// name (`CONOUT$.` and `CONOUT$ ` still name the device).
#[cfg(any(windows, test))]
fn device_stem(stem: &str) -> bool {
    let stem = stem.trim_end_matches(['.', ' ']);
    if stem.is_empty() {
        return false;
    }
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.len() == 4
        && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        || matches!(
            stem.as_str(),
            "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³"
        )
        || ntfs_metadata(&stem)
}

/// Root NTFS metafiles and the well-known children of `$Extend`. These names
/// are reserved by the filesystem, with or without an extension.
#[cfg(any(windows, test))]
fn ntfs_metadata(stem: &str) -> bool {
    matches!(
        stem,
        "$MFT"
            | "$MFTMIRR"
            | "$LOGFILE"
            | "$VOLUME"
            | "$ATTRDEF"
            | "$BITMAP"
            | "$BOOT"
            | "$BADCLUS"
            | "$SECURE"
            | "$UPCASE"
            | "$EXTEND"
            | "$OBJID"
            | "$QUOTA"
            | "$REPARSE"
            | "$USNJRNL"
            | "$RMMETADATA"
            | "$REPAIR"
            | "$DELETED"
            | "$TXF"
            | "$TXFLOG"
            | "$TOPS"
    )
}

/// Validate one Windows component. DOS devices are reserved even when an
/// extension follows them (`NUL.txt` still names the device); a colon in a
/// component names an alternate data stream.
#[cfg(any(windows, test))]
pub(crate) fn validate_component(component: &str) -> Result<(), WindowsPathError> {
    if component.is_empty() || component == "." || component == ".." {
        return Ok(());
    }
    if component.chars().any(|c| c < ' ' || c == '\x7f') {
        return Err(WindowsPathError::ControlCharacter);
    }
    if component.ends_with(['.', ' ']) {
        return Err(WindowsPathError::TrailingDotOrSpace);
    }
    if component.contains(':') {
        return Err(WindowsPathError::AlternateDataStream);
    }
    let stem = component.split('.').next().unwrap_or(component);
    if device_stem(stem) {
        return Err(WindowsPathError::DosDeviceName);
    }
    Ok(())
}

/// Lexically normalize a Windows path spelling without resolving `.` or `..`.
///
/// `\\?\` is removed because it is the Win32 long-path spelling of the same
// object. `\\?\UNC\server\share` is normalized to the equivalent UNC path.
/// `\\.\` is rejected: it enters the device namespace rather than naming a
/// normal file. Drive letters are uppercased and separators are normalized.
#[cfg(any(windows, test))]
#[allow(clippy::manual_strip)]
pub(crate) fn normalize_spelling(input: &str) -> Result<String, WindowsPathError> {
    let mut s = input.replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        s = format!("\\\\{rest}");
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        // Only ordinary absolute drive paths have a Win32-file equivalent.
        // GLOBALROOT, volume GUIDs and every other object-manager spelling stay
        // in the device namespace even when the long-path prefix is removed.
        let drive_path = rest.len() > 2
            && (rest.as_bytes()[0] as char).is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\';
        if !drive_path {
            return Err(WindowsPathError::DeviceNamespace);
        }
        s = rest.to_string();
    } else if s.starts_with("\\\\.\\") || s.starts_with("\\??\\") {
        return Err(WindowsPathError::DeviceNamespace);
    }
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        let drive = s.as_bytes()[0] as char;
        if !drive.is_ascii_alphabetic() {
            return Err(WindowsPathError::InvalidDrive);
        }
        if s.len() == 2 || !s.as_bytes()[2..].starts_with(b"\\") {
            return Err(WindowsPathError::VolumeRelative);
        }
        s = format!("{}{}", drive.to_ascii_uppercase(), &s[1..]);
        for component in s[2..].split('\\').filter(|c| !c.is_empty()) {
            validate_component(component)?;
        }
    } else if let Some(rest) = s.strip_prefix("\\\\") {
        let components: Vec<&str> = rest.split('\\').filter(|c| !c.is_empty()).collect();
        if components.len() < 2 {
            return Err(WindowsPathError::InvalidDrive);
        }
        for component in components {
            validate_component(component)?;
        }
    } else {
        for component in s
            .split('\\')
            .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        {
            validate_component(component)?;
        }
    }
    Ok(s)
}

/// Comparison key used by every Windows permission/root-containment check.
#[cfg(any(windows, test))]
pub(crate) fn comparison_key(input: &str) -> Result<String, WindowsPathError> {
    Ok(normalize_spelling(input)?.to_lowercase())
}

/// Validate a host `Path` on Windows; a no-op elsewhere.
#[cfg(windows)]
pub(crate) fn validate_path(path: &Path) -> std::io::Result<()> {
    validate_path_text(&path.to_string_lossy()).map_err(std::io::Error::other)
}

#[cfg(not(windows))]
pub(crate) fn validate_path(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
pub(crate) fn validate_path_text(input: &str) -> Result<(), WindowsPathError> {
    normalize_spelling(input).map(|_| ())
}

/// Canonicalize an existing path, expanding Windows 8.3 aliases when the
/// operating system can supply the long spelling. This is the canonicalization
/// primitive security-sensitive callers share; on other platforms it is plain
/// `std::fs::canonicalize`.
pub(crate) fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<std::path::PathBuf> {
    let real = std::fs::canonicalize(path.as_ref())?;
    #[cfg(windows)]
    {
        long_path(&real).or(Ok(real))
    }
    #[cfg(not(windows))]
    {
        Ok(real)
    }
}

/// Resolve an existing Windows path through `GetLongPathNameW`, which expands
/// 8.3 aliases. Missing leaves keep the lexical spelling; containment checks
/// additionally compare final paths obtained from opened handles.
#[cfg(windows)]
pub(crate) fn long_path(path: &Path) -> std::io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut len = 512u32;
    loop {
        let mut buf = vec![0u16; len as usize];
        let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), len) };
        if n == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n < len {
            buf.truncate(n as usize);
            return Ok(std::path::PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        len = n + 1;
    }
}

#[cfg(test)]
mod tests {
    use proptest::{prop_assert, prop_assert_eq};
    use super::*;

    #[test]
    fn windows_spellings_normalize_and_reject_aliases() {
        assert_eq!(
            normalize_spelling(r"\\?\c:\work\dir").unwrap(),
            r"C:\work\dir"
        );
        assert_eq!(
            normalize_spelling(r"\\?\UNC\server\share\x").unwrap(),
            r"\\server\share\x"
        );
        assert_eq!(
            comparison_key(r"C:/WORK/File.txt").unwrap(),
            r"c:\work\file.txt"
        );
        assert_eq!(normalize_spelling(r"C:\work\").unwrap(), r"C:\work");
    }

    #[test]
    fn windows_alias_forms_are_rejected() {
        for bad in [
            r"C:\NUL",
            r"C:\con.txt",
            r"C:\COM1",
            r"C:\LPT9.dat",
            r"C:\file:stream",
            r"C:\dir \file",
            r"C:\dir.\file",
            r"\\.\C:\work",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\secret",
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret",
            r"\??\C:\work",
            r"C:\COM¹",
            r"C:\lpt².txt",
            r"\\server",
            r"C:relative",
        ] {
            assert!(normalize_spelling(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn console_and_ntfs_metadata_names_are_rejected() {
        for bad in [
            r"C:\CONIN$",
            r"C:\CONOUT$",
            r"C:\conout$",
            r"C:\ConIn$",
            r"C:\CONOUT$.txt",
            r"C:\conin$.TXT",
            r"C:\dir\CONIN$.log",
            r"C:\CONOUT$.",
            r"C:\CONOUT$ ",
            r"C:\CONOUT$.txt.",
            r"C:\CONIN$.txt ",
            r"CONOUT$",
            r"foo\CONIN$.dat",
            r"C:\CLOCK$",
            r"C:\$Extend",
            r"C:\$extend",
            r"C:\$EXTEND",
            r"C:\$Extend.txt",
            r"C:\work\$MFT",
            r"C:\work\$MFTMirr",
            r"C:\$LogFile",
            r"C:\$Bitmap.dat",
            r"C:\$UpCase",
            r"C:\$Volume",
            r"C:\$Secure",
            r"C:\$AttrDef",
            r"C:\$BadClus",
            r"C:\$Boot",
            r"C:\work\$Extend\$Quota",
            r"C:\work\$Extend\$UsnJrnl",
            r"C:\$ObjId",
            r"C:\$Reparse",
            r"C:\$RmMetadata",
            r"\\server\share\CONOUT$.txt",
            r"\\server\share\$Extend",
        ] {
            assert!(normalize_spelling(bad).is_err(), "{bad} was accepted");
        }
        // Ordinary names that merely resemble the reserved ones stay usable.
        for ok in [
            r"C:\work\CONSOLE",
            r"C:\work\CONOUT",
            r"C:\work\CONIN",
            r"C:\work\$notes.txt",
            r"C:\work\extended",
            r"C:\work\file.txt",
        ] {
            assert!(normalize_spelling(ok).is_ok(), "{ok} was rejected");
        }
    }

    #[test]
    fn unc_and_normal_relative_components_are_validated() {
        assert!(normalize_spelling(r"\\server\share\dir").is_ok());
        assert!(normalize_spelling(r"dir\..\file").is_ok());
        assert!(normalize_spelling(r"dir\nul.txt").is_err());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

        #[test]
        fn windows_form_strings_validate_deterministically(
            components in proptest::collection::vec(
                proptest::prop_oneof![
                    3 => "[A-Za-z0-9_.-]{0,10}",
                    1 => proptest::strategy::Just("NUL".to_string()),
                    1 => proptest::strategy::Just("con.txt".to_string()),
                    1 => proptest::strategy::Just("file:stream".to_string()),
                    1 => proptest::strategy::Just("trail.".to_string()),
                    1 => proptest::strategy::Just("trail ".to_string()),
                    1 => proptest::strategy::Just("é-雪".to_string()),
                    1 => proptest::strategy::Just(String::new()),
                ],
                0..5
            ),
            shape in 0usize..5,
            mixed_separators in proptest::bool::ANY
        ) {
            let sep = if mixed_separators { "/" } else { "\\" };
            let tail = components.join(sep);
            let input = match shape {
                0 => format!("C:{sep}{tail}"),
                1 => format!("\\\\server\\share{sep}{tail}"),
                2 => format!("\\\\?\\C:{sep}{tail}"),
                3 => format!("\\\\.\\C:{sep}{tail}"),
                _ => format!("relative{sep}{tail}"),
            };
            let first = normalize_spelling(&input);
            let second = normalize_spelling(&input);
            prop_assert_eq!(first.is_ok(), second.is_ok(), "{:?}", input);
            if let (Ok(a), Ok(b)) = (&first, &second) {
                prop_assert_eq!(a, b);
            }
            if shape == 3 {
                prop_assert!(matches!(first, Err(WindowsPathError::DeviceNamespace)), "{:?}", input);
            }
            for component in &components {
                let stem = component.split('.').next().unwrap_or(component);
                let invalid = (component.ends_with(['.', ' ']) && component != "." && component != "..")
                    || component.contains(':')
                    || component.chars().any(|c| c < ' ' || c == '\x7f')
                    || device_stem(stem);
                if invalid {
                    prop_assert!(first.is_err(), "{:?} accepted reserved component {:?}", input, component);
                }
            }
        }
    }

}
