//! Live debug tracing for diagnosing provider, tool, MCP and ACP issues.
//!
//! `NYQ_TRACE=1` (or `all`) traces every scope; `NYQ_TRACE=provider,mcp`
//! only those. Lines are appended to `<home>/logs/trace.log`, or to the file
//! `NYQ_TRACE_LOG` names, which turns tracing on by itself. `nyq acp
//! --log-file PATH` does too.
//! Credentials never enter the trace: callers log names, sizes and errors.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

struct Tracer {
    /// None traces every scope.
    scopes: Option<Vec<String>>,
    path: PathBuf,
    file: std::fs::File,
}

static TRACER: Mutex<Option<Tracer>> = Mutex::new(None);

/// Parse `NYQ_TRACE`: None when off, Some(None) for every scope.
fn parse_scopes(value: &str) -> Option<Option<Vec<String>>> {
    let value = value.trim();
    match value.to_ascii_lowercase().as_str() {
        "" | "0" | "off" | "false" | "no" => None,
        "1" | "on" | "true" | "yes" | "all" | "*" => Some(None),
        list => Some(Some(
            list.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        )),
    }
}

/// What to trace and where, from the values of `NYQ_TRACE` and
/// `NYQ_TRACE_LOG`; None when off.
fn from_values(
    home: &Path,
    cwd: &Path,
    trace: Option<&str>,
    log: Option<PathBuf>,
) -> Option<(Option<Vec<String>>, PathBuf)> {
    let log = log.filter(|p| !p.as_os_str().is_empty());
    let scopes = match trace.filter(|v| !v.trim().is_empty()) {
        Some(v) => parse_scopes(v)?,
        // Naming the file is enough.
        None => log.as_ref().map(|_| None)?,
    };
    let path = log.map_or_else(|| home.join("logs/trace.log"), |p| cwd.join(p));
    Some((scopes, path))
}

/// Start tracing from `NYQ_TRACE` / `NYQ_TRACE_LOG`. Problems opening the
/// log file are reported once on stderr.
pub fn init_from_env(home: &Path, cwd: &Path) {
    let trace = std::env::var("NYQ_TRACE").ok();
    let log = std::env::var_os("NYQ_TRACE_LOG").map(PathBuf::from);
    if let Some((scopes, path)) = from_values(home, cwd, trace.as_deref(), log) {
        if let Err(e) = to_file(&path, scopes) {
            eprintln!("nyq: the trace log {}: {e}", path.display());
        }
    }
}

/// Append the trace (for `scopes`, None = all) to `path`.
pub fn to_file(path: &Path, scopes: Option<Vec<String>>) -> std::io::Result<()> {
    let file = crate::tools::safeio::open_append_private(path, false)?;
    install(Tracer {
        scopes,
        path: path.to_path_buf(),
        file,
    });
    Ok(())
}

fn install(t: Tracer) {
    *TRACER.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
}

/// Where the trace goes, for `/status` and `nyq status`; None when off.
pub fn describe() -> Option<String> {
    let guard = TRACER.lock().unwrap_or_else(|e| e.into_inner());
    let t = guard.as_ref()?;
    let scopes = t.scopes.as_ref().map_or("all".to_string(), |s| s.join(","));
    Some(format!("{scopes} → {}", t.path.display()))
}

/// The log being written; None when tracing is off.
pub fn path() -> Option<PathBuf> {
    let guard = TRACER.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map(|t| t.path.clone())
}

/// Write one line for `scope` when that scope is traced. `msg` is only
/// built when it will be written.
pub fn log(scope: &str, msg: impl FnOnce() -> String) {
    let mut guard = TRACER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(t) = guard.as_mut() else { return };
    if t.scopes
        .as_ref()
        .is_some_and(|s| !s.iter().any(|x| x == scope))
    {
        return;
    }
    let line = format!(
        "{} [{scope}] {}\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        escape_message(&msg())
    );
    let _ = t.file.write_all(line.as_bytes());
}

/// Terminal- and log-safe trace text: every control character is visible and
/// newlines cannot split one event into several trace lines.
fn escape_message(msg: &str) -> String {
    crate::textsafe::escape_controls(msg).replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tracer is one per process: tests that set it take turns.
    static TURN: Mutex<()> = Mutex::new(());

    #[test]
    fn scopes_parse() {
        assert_eq!(parse_scopes("0"), None);
        assert_eq!(parse_scopes(""), None);
        assert_eq!(parse_scopes("1"), Some(None));
        assert_eq!(parse_scopes("all"), Some(None));
        assert_eq!(
            parse_scopes("provider, mcp"),
            Some(Some(vec!["provider".to_string(), "mcp".into()]))
        );
    }

    #[test]
    fn a_log_path_alone_turns_tracing_on_and_is_relative_to_the_workspace() {
        let on = |trace: Option<&str>, log: Option<&str>| {
            let log = log.map(PathBuf::from);
            from_values(Path::new("/h"), Path::new("/w"), trace, log)
        };
        assert_eq!(on(None, None), None);
        assert_eq!(on(None, Some("")), None);
        assert_eq!(
            on(Some("1"), None),
            Some((None, "/h/logs/trace.log".into()))
        );
        assert_eq!(on(None, Some("t.log")), Some((None, "/w/t.log".into())));
        assert_eq!(
            on(Some("mcp"), Some("/x/t.log")),
            Some((Some(vec!["mcp".into()]), "/x/t.log".into()))
        );
        assert_eq!(on(Some("0"), Some("t.log")), None);
    }

    #[test]
    fn trace_escapes_terminal_controls_and_unicode_formats() {
        let osc52 = "\u{1b}]52;c;eA==\u{7}";
        let csi = "\u{1b}[2J";
        let out = escape_message(&format!("pre{osc52}mid{csi}\n\u{202e}\t"));
        assert_eq!(out, "pre\\x1b]52;c;eA==\\x07mid\\x1b[2J\\n<U+202E>\\x09");
        assert!(!out.contains('\u{1b}'));
        assert!(!out.contains('\u{202e}'));
    }

    #[test]
    fn file_trace_filters_scopes() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/trace.log");
        to_file(&path, Some(vec!["mcp".into()])).unwrap();
        log("mcp", || "connected\nok".into());
        log("provider", || "hidden".into());
        assert!(describe().unwrap().starts_with("mcp → "));
        *TRACER.lock().unwrap() = None;
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[mcp] connected\\nok"), "{text}");
        assert!(!text.contains("hidden"));
    }

    #[cfg(unix)]
    #[test]
    fn existing_trace_log_is_tightened_and_a_symlink_is_refused() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/trace.log");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"earlier\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        to_file(&path, None).unwrap();
        *TRACER.lock().unwrap() = None;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(std::fs::read_to_string(&path).unwrap().contains("earlier"));

        let fresh = dir.path().join("newdir/trace.log");
        to_file(&fresh, None).unwrap();
        *TRACER.lock().unwrap() = None;
        let dir_mode = std::fs::metadata(fresh.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let err = to_file(&link, None).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
