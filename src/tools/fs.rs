//! Workspace file tools: read, write, edit, list.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use similar::udiff;
use similar::Algorithm;

use super::{Effects, Registry, Tool, ToolCtx, ToolOutput};
use crate::types::ToolSpec;

/// Resolve a possibly relative path against `cwd` without validating it. This
/// spelling helper is for display only; filesystem access uses [`resolve`].
fn resolve_unchecked(cwd: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Resolve and validate a user-supplied filesystem path. On Windows this
/// rejects DOS devices, alternate data streams, volume-relative spellings,
/// trailing dot/space aliases and the device namespace before any permission,
/// read, preview or write decision is made.
fn resolve(cwd: &Path, p: &str) -> Result<PathBuf, String> {
    #[cfg(windows)]
    crate::winpath::validate_path_text(p).map_err(|e| format!("invalid path {p:?}: {e}"))?;
    let path = resolve_unchecked(cwd, p);
    crate::winpath::validate_path(&path).map_err(|e| format!("invalid path {p:?}: {e}"))?;
    Ok(path)
}

/// Path as shown to the user: relative to the process cwd when inside it.
fn display_path(path: &Path) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    path.strip_prefix(&cwd)
        .map(|r| {
            if r.as_os_str().is_empty() {
                ".".into()
            } else {
                super::slash_path(r)
            }
        })
        .unwrap_or_else(|_| super::slash_path(path))
}

/// Path argument resolved against the process cwd (for `summary`, which has no ctx).
fn summary_path(args: &Value) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let p = args.get("path").and_then(Value::as_str).unwrap_or(".");
    display_path(&resolve_unchecked(&cwd, p))
}

fn unified_diff(path: &Path, old: &str, new: &str) -> String {
    let p = display_path(path);
    let (a, b) = (format!("a/{p}"), format!("b/{p}"));
    udiff::unified_diff(
        Algorithm::Myers,
        old,
        new,
        3,
        Some((a.as_str(), b.as_str())),
    )
}

/// First `n` lines of `text`, with a truncation marker.
fn head(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = lines.iter().take(n).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > n {
        out.push_str("\n…");
    }
    out
}

fn int_arg(args: &Value, name: &str) -> Option<i64> {
    args.get(name)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
}

/// The `path` argument as a write target, unresolved (dispatch resolves it
/// against the workspace). A missing path counts as the root, keeping the
/// call serial until argument validation rejects it anyway.
fn write_target(args: &Value) -> Vec<PathBuf> {
    vec![PathBuf::from(
        args.get("path").and_then(Value::as_str).unwrap_or_default(),
    )]
}

/// The directory a `path`-or-root tool reads (list_dir, glob, grep).
pub(super) fn dir_read_paths(args: &Value, cwd: &Path) -> Vec<PathBuf> {
    let p = args.get("path").and_then(Value::as_str).unwrap_or(".");
    crate::agent::lexical(cwd, p).into_iter().collect()
}

/// `edit_file` refuses files larger than this rather than rewriting a prefix.
const MAX_SCAN_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024 * 1024;
const DISPLAY_CHARS: usize = 2000;

// --------------------------------------------------------- approved plans

#[derive(Clone)]
struct TextPlan {
    path: PathBuf,
    base_hash: [u8; 32],
    new: String,
    diff: String,
}

/// Store the exact write outcome computed for this call's preview on the
/// per-call context. Execution consumes it only after proving every input
/// file's bytes are unchanged; otherwise the write is refused and must be
/// approved again.
fn remember_plan<T: 'static + Send + Sync>(ctx: &ToolCtx, plan: T) {
    *ctx.approval_plan.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(plan));
}

fn take_plan<T: 'static + Send + Sync>(ctx: &ToolCtx) -> Option<T> {
    let boxed = ctx
        .approval_plan
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()?;
    boxed.downcast::<T>().ok().map(|plan| *plan)
}

fn remember_text_plan(ctx: &ToolCtx, path: &Path, old: &str, new: &str, diff: &str) {
    remember_plan(
        ctx,
        TextPlan {
            path: path.to_path_buf(),
            base_hash: hash_bytes(old.as_bytes()),
            new: new.to_string(),
            diff: diff.to_string(),
        },
    );
}

fn changed_after_approval(tool: &str, path: &Path) -> ToolOutput {
    ToolOutput::err(format!(
        "{tool}: {} changed after the approval preview was computed, so nothing was written.          Read the file again and make a new call.",
        display_path(path)
    ))
}

type ApprovedTextEdit = Result<(String, String, [u8; 32]), ToolOutput>;

/// Consume this call's cached text edit and prove that the file's bytes are
/// still the bytes the preview planned from. The returned `new`/`diff` are
/// exactly the approved computation; no replacement or range selection is
/// repeated.
fn approved_text_plan(
    tool: &str,
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
) -> Option<ApprovedTextEdit> {
    let plan: TextPlan = take_plan(ctx)?;
    if plan.path != path {
        return None;
    }
    Some((|| {
        let bytes = load_edit_bytes(ctx, user_path, path, tool)?;
        if hash_bytes(&bytes) != plan.base_hash {
            return Err(changed_after_approval(tool, path));
        }
        Ok((plan.new, plan.diff, plan.base_hash))
    })())
}

// --------------------------------------------------------------- read guard

/// Streaming SHA-256 of a regular file. Mtime and length are metadata a
/// same-length rewrite can preserve or coincidentally reuse; freshness must
/// be the bytes themselves.
fn content_hash(path: &Path) -> Option<[u8; 32]> {
    use sha2::Digest;
    let mut file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match std::io::Read::read(&mut file, &mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return None,
        }
    }
    Some(hasher.finalize().into())
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

/// Per-session record of files `read_file` returned, simple shell commands
/// printed or scanned, or the write tools touched, each with the content
/// hash seen then. Mutating tools refuse an
/// existing file that was never recorded ("read it first") or whose bytes
/// changed ("re-read"); a missing file (a creation) passes unconditionally,
/// as does the guard when the `read_before_edit` setting is off. Files the
/// model creates are recorded, so a fresh write stays editable.
#[derive(Default)]
pub(crate) struct FileLedger {
    seen: std::sync::Mutex<HashMap<PathBuf, [u8; 32]>>,
}

impl FileLedger {
    /// Canonical spelling of `path` when it exists, else lexical: a read
    /// through one spelling covers edits through a symlink alias.
    fn key(path: &Path) -> PathBuf {
        crate::winpath::canonicalize(path).unwrap_or_else(|_| super::lexical(path))
    }

    /// Record `path`'s current content hash (a successful read or write).
    pub(crate) fn note(&self, path: &Path) {
        if let Some(hash) = content_hash(path) {
            self.note_stamp(path, hash);
        }
    }

    /// The content hash [`note`](Self::note) would record for `path` now;
    /// None for anything but a readable regular file.
    pub(crate) fn stamp(path: &Path) -> Option<[u8; 32]> {
        content_hash(path)
    }

    /// Record a content hash captured earlier with [`stamp`](Self::stamp).
    /// Shell reads are stamped when the command starts and committed only
    /// after it succeeds, so a change made later in the same command still
    /// looks stale to the next edit.
    pub(crate) fn note_stamp(&self, path: &Path, hash: [u8; 32]) {
        self.seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(Self::key(path), hash);
    }

    /// Record `path` when it is a binary file (judged by its head): one the
    /// model saw listed (`list_dir`, `glob`) but can never read as text, so
    /// seeing it is what lets it be overwritten or deleted. Text files
    /// still need a read.
    pub(crate) fn note_binary(&self, path: &Path) {
        use std::io::Read;
        if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return;
        }
        let mut head = Vec::with_capacity(8192);
        let read = fs::File::open(path).and_then(|f| f.take(8192).read_to_end(&mut head));
        let binary = read.is_ok()
            && (head.contains(&0)
                || std::str::from_utf8(&head).is_err_and(|e| e.error_len().is_some()));
        if binary {
            self.note(path);
        }
    }

    /// Forget every record: a fresh conversation has read nothing.
    pub(crate) fn clear(&self) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// `Err` explains to the model why `path` may not be written.
    pub(crate) fn check(&self, tool: &str, path: &Path) -> Result<(), String> {
        if !crate::settings::current().read_before_edit {
            return Ok(());
        }
        if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return Ok(());
        };
        let recorded = {
            let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            seen.get(&Self::key(path)).copied()
        };
        match recorded {
            None => Err(format!(
                "{tool}: {} has not been read in this session; read it first.",
                display_path(path)
            )),
            Some(seen) if Some(seen) != content_hash(path) => Err(format!(
                "{tool}: {} changed on disk since you last read it; re-read it.",
                display_path(path)
            )),
            Some(_) => Ok(()),
        }
    }
}

/// Freshness rule for edits whose own context proves the target bytes
/// (`edit_file`, `multi_edit`, patch updates). An unread file is read as part
/// of computing the exact replacement and its approval diff, so requiring a
/// separate read_file call only costs a round trip. Do not stamp the ledger
/// here: a failed match must not make a later blind overwrite look read. A
/// successful write stamps it. An externally changed file is still refused
/// because the model's information is stale. Whole-file writes, deletes and
/// regex-range edits keep the stricter read-first rule.
fn check_precision_edit(ledger: &FileLedger, tool: &str, path: &Path) -> Result<(), String> {
    match ledger.check(tool, path) {
        Err(e) if e.ends_with("read it first.") => Ok(()),
        other => other,
    }
}

/// Open a regular file. Directories and devices are rejected before any byte
/// is copied (so `/dev/zero` cannot grow without bound).
fn check_regular_file(path: &Path, file: fs::File) -> Result<fs::File, ToolOutput> {
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            return Err(ToolOutput::err(format!(
                "read_file: {e}: {}",
                display_path(path)
            )))
        }
    };
    if meta.is_dir() {
        return Err(ToolOutput::err(format!(
            "read_file: {} is a directory (use list_dir).",
            display_path(path)
        )));
    }
    if !meta.is_file() {
        return Err(ToolOutput::err(format!(
            "read_file: {} is not a regular file.",
            display_path(path)
        )));
    }
    Ok(file)
}

fn open_regular_error(path: &Path, e: std::io::Error) -> ToolOutput {
    if e.kind() == std::io::ErrorKind::NotFound {
        ToolOutput::err(format!("read_file: file not found: {}", display_path(path)))
    } else {
        ToolOutput::err(format!("read_file: {e}: {}", display_path(path)))
    }
}

fn open_regular(path: &Path) -> Result<fs::File, ToolOutput> {
    if let Err(e) = crate::winpath::validate_path(path) {
        return Err(ToolOutput::err(format!("read_file: invalid path: {e}")));
    }
    // Windows refuses to open a directory at all, so name the problem first.
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(ToolOutput::err(format!(
            "read_file: {} is a directory (use list_dir).",
            display_path(path)
        )));
    }
    // Open once without following symlinks and read from exactly that fd.
    // This closes the approval/classification-to-read swap race and means a
    // workspace symlink cannot silently turn an inside-looking read into
    // outside-workspace content.
    let file = match crate::tools::safeio::open_read_no_symlinks(path) {
        Ok(f) => f,
        Err(e) => return Err(open_regular_error(path, e)),
    };
    check_regular_file(path, file)
}

/// Open a workspace read through the same confined symlink rules as workspace
/// writes: on Linux, links that stay inside the workspace resolve; links that
/// leave it fail closed. Paths outside every writable root keep the stricter
/// no-symlink read used for explicitly approved outside reads.
fn open_regular_rooted(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
) -> Result<fs::File, ToolOutput> {
    if let Err(e) = crate::winpath::validate_path(path) {
        return Err(ToolOutput::err(format!("read_file: invalid path: {e}")));
    }
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(ToolOutput::err(format!(
            "read_file: {} is a directory (use list_dir).",
            display_path(path)
        )));
    }
    let rooted = write_root(ctx, user_path, path).and_then(|root| {
        relative_in(root, user_path, path)
            .ok()
            .map(|rel| (root, rel))
    });
    let file = match rooted {
        Some((root, rel)) => match super::safeio::open_read_beneath(root, &rel) {
            Ok(f) => f,
            Err(e) => return Err(open_regular_error(path, e)),
        },
        None => match super::safeio::open_read_no_symlinks(path) {
            Ok(f) => f,
            Err(e) => return Err(open_regular_error(path, e)),
        },
    };
    check_regular_file(path, file)
}

enum ScanLine {
    Eof,
    Line(Vec<u8>),
    /// No newline within [`MAX_LINE_BYTES`]. `prefix` is that many bytes;
    /// the rest of the line has been discarded.
    TooLong(Vec<u8>),
}

fn fill_has(buf: &[u8], byte: u8) -> Option<usize> {
    buf.iter().position(|b| *b == byte)
}

/// Next logical line, bounded to [`MAX_LINE_BYTES`]. A NUL anywhere is an error.
fn next_line(reader: &mut impl std::io::BufRead, path: &Path) -> Result<ScanLine, ToolOutput> {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) => {
                return Err(ToolOutput::err(format!(
                    "read_file: {e}: {}",
                    display_path(path)
                )))
            }
        };
        if available.is_empty() {
            return Ok(if buf.is_empty() {
                ScanLine::Eof
            } else {
                ScanLine::Line(buf)
            });
        }
        let room = MAX_LINE_BYTES - buf.len();
        let scan = &available[..available.len().min(room)];
        if let Some(i) = fill_has(scan, 0) {
            if fill_has(&scan[..i], b'\n').is_none() {
                return Err(ToolOutput::err(format!(
                    "read_file: {} is a binary file.",
                    display_path(path)
                )));
            }
        }
        if let Some(i) = fill_has(scan, b'\n') {
            buf.extend_from_slice(&available[..=i]);
            reader.consume(i + 1);
            return Ok(ScanLine::Line(buf));
        }
        if available.len() > room {
            buf.extend_from_slice(scan);
            reader.consume(room);
            skip_rest(reader, path)?;
            return Ok(ScanLine::TooLong(buf));
        }
        let n = available.len();
        buf.extend_from_slice(available);
        reader.consume(n);
    }
}

fn skip_rest(reader: &mut impl std::io::BufRead, path: &Path) -> Result<(), ToolOutput> {
    loop {
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) => {
                return Err(ToolOutput::err(format!(
                    "read_file: {e}: {}",
                    display_path(path)
                )))
            }
        };
        if available.is_empty() {
            return Ok(());
        }
        if let Some(i) = fill_has(available, 0) {
            if fill_has(&available[..i], b'\n').is_none() {
                return Err(ToolOutput::err(format!(
                    "read_file: {} is a binary file.",
                    display_path(path)
                )));
            }
        }
        if let Some(i) = fill_has(available, b'\n') {
            reader.consume(i + 1);
            return Ok(());
        }
        let n = available.len();
        reader.consume(n);
    }
}

fn line_text(bytes: &[u8], path: &Path, cut: bool) -> Result<String, ToolOutput> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(t) => Ok(t.to_string()),
        Err(e) if cut && e.error_len().is_none() => {
            match std::str::from_utf8(&bytes[..e.valid_up_to()]) {
                Ok(t) => Ok(t.to_string()),
                Err(_) => Err(ToolOutput::err(format!(
                    "read_file: {} is not UTF-8 text.",
                    display_path(path)
                ))),
            }
        }
        Err(_) => Err(ToolOutput::err(format!(
            "read_file: {} is not UTF-8 text.",
            display_path(path)
        ))),
    }
}

fn push_numbered(out: &mut String, n: u64, line: &str, exceeds: bool) {
    if exceeds || line.chars().count() > DISPLAY_CHARS {
        let shown: String = line.chars().take(DISPLAY_CHARS).collect();
        let note = if exceeds { " [line exceeds 1 MiB]" } else { "" };
        out.push_str(&format!("{n:>6}\t{shown}…{note}\n"));
    } else {
        out.push_str(&format!("{n:>6}\t{line}\n"));
    }
}

/// The whole file as UTF-8 text, with the same checks `read_file` applies
/// (regular file, no NUL, UTF-8).
pub(crate) fn file_text(path: &Path) -> Result<String, ToolOutput> {
    let file = open_regular(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut out = String::new();
    loop {
        let scanned = next_line(&mut reader, path)?;
        let (bytes, exceeds) = match scanned {
            ScanLine::Eof => break,
            ScanLine::Line(b) => (b, false),
            ScanLine::TooLong(b) => (b, true),
        };
        let text = line_text(&bytes, path, exceeds)?;
        out.push_str(&text);
        out.push('\n');
    }
    Ok(out)
}

/// The whole file numbered like `read_file` (`     N\tline`).
pub(crate) fn file_numbered(path: &Path) -> Result<String, ToolOutput> {
    let file = open_regular(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut out = String::new();
    let mut line_no: u64 = 0;
    loop {
        let scanned = next_line(&mut reader, path)?;
        let (bytes, exceeds) = match scanned {
            ScanLine::Eof => break,
            ScanLine::Line(b) => (b, false),
            ScanLine::TooLong(b) => (b, true),
        };
        let text = line_text(&bytes, path, exceeds)?;
        line_no += 1;
        push_numbered(&mut out, line_no, &text, exceeds);
    }
    Ok(out)
}

// --------------------------------------------------------------------------- read_file

struct ReadFile;

#[async_trait::async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file as numbered lines (\"N\\tline\"), from line `offset` (1-based), up to \
                `limit` lines or about 12 KB; a longer file ends with the offset to continue from. \
                A PNG, JPEG, GIF or WebP file is shown as an image."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Relative to the workspace, or absolute."},
                    "offset": {"type": "integer"},
                    "limit": {"type": "integer", "description": "Default 2000."}
                },
                "required": ["path"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        if super::outside_path_arg(cwd, args) {
            return true;
        }
        let Some(p) = args.get("path").and_then(Value::as_str) else {
            return false;
        };
        resolve(cwd, p)
            .ok()
            .is_some_and(|path| super::likely_secret_path(&path))
    }

    fn effects(&self, _args: &Value) -> Effects {
        Effects::reads_only()
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(p) = args.get("path").and_then(Value::as_str) else {
            return ToolOutput::err("read_file: missing required argument `path`.");
        };
        let path = match resolve(&ctx.cwd, p) {
            Ok(path) => path,
            Err(e) => return ToolOutput::err(format!("read_file: {e}")),
        };
        if let Some(msg) = super::SecretRoots::load().reject(p, &path) {
            return ToolOutput::err(format!("read_file: {msg}"));
        }
        if crate::profiles::is_ci() && crate::git_repo::is_git_credential_metadata_path(&ctx.cwd, p)
        {
            return ToolOutput::err(
                "read_file: repository-local git config and credential helper files are unavailable in the CI profile",
            );
        }
        let offset = int_arg(&args, "offset").unwrap_or(1);
        let limit = int_arg(&args, "limit").unwrap_or(2000);
        if offset < 1 {
            return ToolOutput::err(format!(
                "read_file: offset must be at least 1, got {offset}."
            ));
        }
        if limit < 1 {
            return ToolOutput::err(format!("read_file: limit must be at least 1, got {limit}."));
        }
        let file = match open_regular_rooted(ctx, p, &path) {
            Ok(f) => f,
            Err(e) => return e,
        };
        // Reported as binary (or not text): the model has seen the file, so
        // it may overwrite or delete it.
        let unreadable = |e: ToolOutput| {
            if e.content.ends_with(" is a binary file.")
                || e.content.ends_with(" is not UTF-8 text.")
            {
                ctx.file_ledger.note(&path);
            }
            e
        };
        let mut reader = std::io::BufReader::new(file);
        // Text can start with a GIF's letters; an image also has a NUL early on.
        let is_image = std::io::BufRead::fill_buf(&mut reader)
            .is_ok_and(|b| super::image::media_type(b).is_some() && b.contains(&0));
        if is_image {
            ctx.file_ledger.note(&path);
            return super::image::read_file(reader, p, ctx);
        }
        let mut out = String::new();
        let mut line_no: u64 = 0;
        let mut emitted: u64 = 0;
        let mut more: u64 = 0;
        // Whole lines up to the byte cap; the rest is paged with `offset`.
        let cap = crate::limits::get("read_file_bytes");
        let mut capped = false;
        let limit = limit as u64;
        let offset = offset as u64;
        loop {
            let scanned = match next_line(&mut reader, &path) {
                Ok(s) => s,
                Err(e) => return unreadable(e),
            };
            let (bytes, exceeds) = match scanned {
                ScanLine::Eof => break,
                ScanLine::Line(b) => (b, false),
                ScanLine::TooLong(b) => (b, true),
            };
            let text = match line_text(&bytes, &path, exceeds) {
                Ok(t) => t,
                Err(e) => return unreadable(e),
            };
            line_no += 1;
            if line_no < offset {
                continue;
            }
            if emitted < limit && !capped {
                let before = out.len();
                push_numbered(&mut out, line_no, &text, exceeds);
                if emitted > 0 && cap.is_some_and(|c| out.len() > c) {
                    out.truncate(before);
                    capped = true;
                    more += 1;
                } else {
                    emitted += 1;
                }
            } else {
                more += 1;
            }
        }
        if line_no == 0 {
            ctx.file_ledger.note(&path);
            return ToolOutput::ok(format!("read_file: {} is empty.", display_path(&path)));
        }
        if emitted == 0 {
            return ToolOutput::err(format!(
                "read_file: offset {offset} is past the end of {} ({line_no} lines).",
                display_path(&path)
            ));
        }
        if more > 0 {
            let why = if capped {
                format!("output capped at {} KB; ", cap.unwrap_or_default() / 1024)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "({why}{more} more lines below — use offset {} to read on)\n",
                offset + emitted
            ));
        }
        ctx.file_ledger.note(&path);
        let real = crate::winpath::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let mut output = ToolOutput::ok(out);
        if !real.starts_with(&ctx.cwd) {
            output.provenance = Some(Box::new(crate::taint::Provenance {
                labels: vec![crate::taint::Label::File(
                    real.to_string_lossy().into_owned(),
                )],
                writes: Vec::new(),
                ..Default::default()
            }));
        }
        output
    }
}

// --------------------------------------------------------------------------- list_dir

struct ListDir;

#[async_trait::async_trait]
impl Tool for ListDir {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_dir".into(),
            description:
                "List a directory (default: the workspace), sorted, up to 500 entries; directories end in '/'."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "limit": {"type": "integer", "description": "Default and maximum 500."}
                }
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        super::outside_path_arg(cwd, args)
    }

    fn effects(&self, _args: &Value) -> Effects {
        Effects::reads_only()
    }

    fn read_paths(&self, args: &Value, cwd: &Path) -> Vec<PathBuf> {
        dir_read_paths(args, cwd)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let user = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let path = match resolve(&ctx.cwd, user) {
            Ok(path) => path,
            Err(e) => return ToolOutput::err(format!("list_dir: {e}")),
        };
        if let Some(msg) = super::SecretRoots::load().reject(user, &path) {
            return ToolOutput::err(format!("list_dir: {msg}"));
        }
        if !path.is_dir() {
            if !path.exists() {
                return ToolOutput::err(format!(
                    "list_dir: no such directory: {}",
                    display_path(&path)
                ));
            }
            return ToolOutput::err(format!(
                "list_dir: {} is not a directory.",
                display_path(&path)
            ));
        }
        let entries = match fs::read_dir(&path) {
            Ok(rd) => rd,
            Err(e) => return ToolOutput::err(format!("list_dir: {e}: {}", display_path(&path))),
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    format!("{name}/")
                } else {
                    name
                }
            })
            .collect();
        names.sort();
        // A listed binary file counts as seen for the read-before-edit guard.
        for name in names.iter().take(500).filter(|n| !n.ends_with('/')) {
            ctx.file_ledger.note_binary(&path.join(name));
        }
        let total = names.len();
        if total == 0 {
            return ToolOutput::ok(format!("list_dir: {} is empty.", display_path(&path)));
        }
        let limit = int_arg(&args, "limit").unwrap_or(500).clamp(1, 500) as usize;
        let mut out = names.into_iter().take(limit).collect::<Vec<_>>().join("\n");
        if total > limit {
            out.push_str(&format!(
                "\n({} more entries{})",
                total - limit,
                if limit < 500 {
                    "; raise limit to see more"
                } else {
                    ""
                }
            ));
        }
        ToolOutput::ok(out)
    }
}

// -------------------------------------------------------------------------- write_file

/// The path a write will really target, resolving an existing final symlink
/// even when its target does not exist yet, then the canonical existing
/// prefix. This is a preview-only spelling helper; the write itself still goes
/// through `safeio`'s confined implementation.
fn write_target_path(path: &Path) -> PathBuf {
    let mut current = super::lexical(path);
    for _ in 0..40 {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let Ok(link) = fs::read_link(&current) else {
                    break;
                };
                let next = if link.is_absolute() {
                    link
                } else {
                    current.parent().unwrap_or(Path::new(".")).join(link)
                };
                current = super::lexical(&next);
            }
            Ok(_) => return crate::winpath::canonicalize(&current).unwrap_or(current),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => break,
        }
    }
    let mut missing = Vec::new();
    let mut at = current.as_path();
    loop {
        if let Ok(real) = crate::winpath::canonicalize(at) {
            let mut out = real;
            for part in missing.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = at.file_name() else { break };
        missing.push(name.to_os_string());
        match at.parent() {
            Some(parent) if parent != at => at = parent,
            _ => break,
        }
    }
    current
}

/// The resolved spelling shown whenever an approved write goes through an
/// existing final symlink. The link itself stays in place; this note makes
/// the real target part of what the user approves.
fn write_symlink_note(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.file_type().is_symlink().then(|| {
        format!(
            "symlink: {} resolves to {}",
            display_path(path),
            display_path(&write_target_path(path))
        )
    })
}

fn under_resolved(root: &Path, path: &Path) -> bool {
    let root = crate::winpath::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    path.starts_with(root)
}

/// Whether a write preview must not open the existing target before the write
/// is authorized: likely-secret or credential-store files, and targets that
/// really land outside the workspace/extra writable roots.
fn write_preview_protected(ctx: &ToolCtx, path: &Path) -> bool {
    if super::likely_secret_path(path) || super::SecretRoots::load().blocks_path(path) {
        return true;
    }
    let target = write_target_path(path);
    !under_resolved(&ctx.cwd, &target)
        && !ctx
            .sandbox
            .writable
            .iter()
            .any(|root| under_resolved(root, &target))
}

/// Preview text for a target whose existing bytes stay unread until the write
/// is authorized. The new content is already part of the requested write; the
/// old content is represented only by existence/type metadata.
fn protected_write_preview(path: &Path, content: &str) -> String {
    match fs::metadata(path) {
        Ok(meta) => format!(
            "overwrites existing file: {} ({} bytes; existing content withheld until approval)\nnew content:\n{}",
            display_path(path),
            meta.len(),
            head(content, 30)
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("new file: {}\n{}", display_path(path), head(content, 30))
        }
        Err(_) => format!(
            "cannot inspect existing target: {}\nnew content:\n{}",
            display_path(path),
            head(content, 30)
        ),
    }
}

/// The pre-authorization preview. Ordinary workspace files keep the full diff;
/// protected targets use metadata plus the proposed new content instead.
fn write_approval_preview(ctx: &ToolCtx, path: &Path, content: &str) -> String {
    let body = if write_preview_protected(ctx, path) {
        protected_write_preview(path, content)
    } else {
        write_preview(path, content)
    };
    match write_symlink_note(path) {
        Some(note) => format!("{note}\n{body}"),
        None => body,
    }
}

/// Diff / new-file text for writing `content` to `path`. No side effects.
fn write_preview(path: &Path, content: &str) -> String {
    match super::safeio::read_capped(path, MAX_SCAN_BYTES) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("new file: {}\n{}", display_path(path), head(content, 30))
        }
        Err(_) => format!("cannot preview {}", display_path(path)),
        Ok(bytes) if bytes.len() as u64 > MAX_SCAN_BYTES => {
            format!("replaces a file larger than 8 MiB: {}", display_path(path))
        }
        Ok(bytes) => {
            let len = bytes.len();
            match String::from_utf8(bytes) {
                Ok(old) => unified_diff(path, &old, content),
                Err(_) => format!("replaces binary file: {} ({len} bytes)", display_path(path)),
            }
        }
    }
}

struct WriteFile;

#[async_trait::async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description:
                "Write a whole file (creating parent directories), replacing any existing content."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string", "description": "The whole new content."}
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn effects(&self, args: &Value) -> Effects {
        Effects::writes_to(write_target(args))
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<String> {
        let p = args.get("path")?.as_str()?;
        let content = args.get("content")?.as_str()?;
        Some(write_approval_preview(
            ctx,
            &resolve(&ctx.cwd, p).ok()?,
            content,
        ))
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(p) = args.get("path").and_then(Value::as_str) else {
            return ToolOutput::err("write_file: missing required argument `path`.");
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return ToolOutput::err("write_file: missing required argument `content`.");
        };
        let path = match resolve(&ctx.cwd, p) {
            Ok(path) => path,
            Err(e) => return ToolOutput::err(format!("write_file: {e}")),
        };
        if let Some(msg) = sandbox_denied(ctx, p, &path, "write_file") {
            return ToolOutput::err(msg);
        }
        if let Err(e) = ctx.file_ledger.check("write_file", &path) {
            return ToolOutput::err(e);
        }
        let preview = write_preview(&path, content);
        if let Err(e) = commit_write_file(ctx, p, &path, content.as_bytes()) {
            return ToolOutput::err(format!("write_file: {e}: {}", display_path(&path)));
        }
        ctx.file_ledger.note(&path);
        ToolOutput {
            content: format!(
                "Wrote {} lines to {}.",
                content.lines().count(),
                display_path(&path)
            ),
            display: (!preview.is_empty()).then_some(preview),
            ..ToolOutput::default()
        }
    }
}

// --------------------------------------------------------------------------- edit_file

struct EditFile;

#[async_trait::async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description:
                "Replace `old_string` with `new_string` in a text file (exact match; line endings kept). \
                Fails if it is missing, or not unique unless replace_all."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "Exact text; include nearby lines to make it unique."},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_string", "new_string"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn effects(&self, args: &Value) -> Effects {
        Effects::writes_to(write_target(args))
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<String> {
        let p = args.get("path")?.as_str()?;
        let path = resolve(&ctx.cwd, p).ok()?;
        let (old, new) = apply_edit(ctx, p, &path, args).ok()?;
        let diff = unified_diff(&path, &old, &new);
        remember_text_plan(ctx, &path, &old, &new, &diff);
        Some(diff)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(p) = args.get("path").and_then(Value::as_str) else {
            return ToolOutput::err("edit_file: missing required argument `path`.");
        };
        if args.get("old_string").and_then(Value::as_str).is_none() {
            return ToolOutput::err("edit_file: missing required argument `old_string`.");
        }
        if args.get("new_string").and_then(Value::as_str).is_none() {
            return ToolOutput::err("edit_file: missing required argument `new_string`.");
        }
        let path = match resolve(&ctx.cwd, p) {
            Ok(path) => path,
            Err(e) => return ToolOutput::err(format!("edit_file: {e}")),
        };
        if let Some(msg) = sandbox_denied(ctx, p, &path, "edit_file") {
            return ToolOutput::err(msg);
        }
        if let Err(e) = check_precision_edit(&ctx.file_ledger, "edit_file", &path) {
            return ToolOutput::err(e);
        }
        let (new, diff, base_hash) = match approved_text_plan("edit_file", ctx, p, &path) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return e,
            None => {
                let (old, new) = match apply_edit(ctx, p, &path, &args) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                {
                    let base_hash = hash_bytes(old.as_bytes());
                    let diff = unified_diff(&path, &old, &new);
                    (new, diff, base_hash)
                }
            }
        };
        if let Err(message) = validate_edit_base(ctx, p, &path, base_hash, "edit_file") {
            return ToolOutput::err(message);
        }
        if let Err(e) = commit_bytes(ctx, p, &path, new.as_bytes()) {
            return ToolOutput::err(format!("edit_file: {e}: {}", display_path(&path)));
        }
        ctx.file_ledger.note(&path);
        ToolOutput {
            content: format!("Edited {}.", display_path(&path)),
            display: (!diff.is_empty()).then_some(diff),
            ..ToolOutput::default()
        }
    }
}

/// `None` when this write is allowed by the sandbox. Read-only refuses every
/// write; workspace-write allows the workspace and any extra writable roots.
fn sandbox_denied(ctx: &ToolCtx, user_path: &str, path: &Path, tool: &str) -> Option<String> {
    let allowed = match ctx.sandbox.mode {
        crate::sandbox::Mode::Off => true,
        crate::sandbox::Mode::ReadOnly => false,
        crate::sandbox::Mode::WorkspaceWrite => {
            crate::agent::inside(&ctx.cwd, user_path)
                || ctx
                    .sandbox
                    .writable
                    .iter()
                    .any(|root| crate::agent::inside(root, path.to_str().unwrap_or("")))
        }
    };
    if allowed {
        return None;
    }
    Some(match ctx.sandbox.mode {
        crate::sandbox::Mode::ReadOnly => format!(
            "{tool}: sandbox is read-only; refusing to write {}",
            display_path(path)
        ),
        _ => format!(
            "{tool}: sandbox is workspace-write; refusing to write outside the workspace: {}",
            display_path(path)
        ),
    })
}

/// Root a sandboxed write must stay under, when one applies.
fn write_root<'a>(ctx: &'a ToolCtx, user_path: &str, path: &Path) -> Option<&'a Path> {
    if crate::agent::inside(&ctx.cwd, user_path) {
        return Some(ctx.cwd.as_path());
    }
    let shown = path.to_str().unwrap_or("");
    ctx.sandbox
        .writable
        .iter()
        .find(|root| crate::agent::inside(root, user_path) || crate::agent::inside(root, shown))
        .map(std::path::PathBuf::as_path)
}

fn relative_in(root: &Path, user_path: &str, path: &Path) -> std::io::Result<std::path::PathBuf> {
    super::safeio::relative_under(root, user_path)
        .or_else(|| {
            path.to_str()
                .and_then(|p| super::safeio::relative_under(root, p))
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path escapes the sandbox root",
            )
        })
}

/// Replace `path`. Unsandboxed writes may follow a final symlink and then
/// replace that target atomically. Sandboxed writes never follow a dangling
/// link into a newly created target.
fn commit_bytes(ctx: &ToolCtx, user_path: &str, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if ctx.sandbox.mode == crate::sandbox::Mode::Off {
        return super::safeio::write_atomic(path, bytes);
    }
    let root = write_root(ctx, user_path, path).unwrap_or(ctx.cwd.as_path());
    let rel = relative_in(root, user_path, path)?;
    super::safeio::write_beneath(root, &rel, bytes)
}

/// Create `path` as a new regular file. Creation never follows a final
/// symlink; in a sandbox it refuses symlinks in every path component and the
/// create is exclusive, so an entry appearing after approval fails instead of
/// being overwritten or resolved elsewhere.
fn commit_create(ctx: &ToolCtx, user_path: &str, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if ctx.sandbox.mode == crate::sandbox::Mode::Off {
        return super::safeio::create_atomic(path, bytes);
    }
    let root = write_root(ctx, user_path, path).unwrap_or(ctx.cwd.as_path());
    let rel = relative_in(root, user_path, path)?;
    super::safeio::create_beneath(root, &rel, bytes)
}

/// Commit a whole-file write. A missing target is created with the exclusive
/// no-follow path above; an existing dangling symlink is refused rather than
/// silently turning this into creation at its hidden target. A symlink that
/// already resolves keeps the deliberate edit-through-link behaviour.
fn commit_write_file(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => match fs::metadata(path) {
            Ok(_) => commit_bytes(ctx, user_path, path, bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to create through a dangling symlink",
            )),
            Err(e) => Err(e),
        },
        Ok(_) => commit_bytes(ctx, user_path, path, bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            commit_create(ctx, user_path, path, bytes)
        }
        Err(e) => Err(e),
    }
}

/// Remove `path` under the same sandbox rules as [`commit_bytes`].
fn commit_delete(ctx: &ToolCtx, user_path: &str, path: &Path) -> std::io::Result<()> {
    if ctx.sandbox.mode == crate::sandbox::Mode::Off {
        return fs::remove_file(path);
    }
    let root = write_root(ctx, user_path, path).unwrap_or(ctx.cwd.as_path());
    let rel = relative_in(root, user_path, path)?;
    super::safeio::remove_beneath(root, &rel)
}

fn load_edit_bytes(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    tool: &str,
) -> Result<Vec<u8>, ToolOutput> {
    if path.is_dir() {
        return Err(ToolOutput::err(format!(
            "{tool}: {} is a directory.",
            display_path(path)
        )));
    }
    let loaded = if ctx.sandbox.mode == crate::sandbox::Mode::Off {
        super::safeio::read_capped(path, MAX_SCAN_BYTES)
    } else {
        let root = write_root(ctx, user_path, path).unwrap_or(ctx.cwd.as_path());
        match relative_in(root, user_path, path) {
            Ok(rel) => super::safeio::read_beneath(root, &rel, MAX_SCAN_BYTES),
            Err(e) => Err(e),
        }
    };
    match loaded {
        Ok(bytes) if bytes.len() as u64 > MAX_SCAN_BYTES => Err(ToolOutput::err(format!(
            "{tool}: {} is larger than 8 MiB.",
            display_path(path)
        ))),
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ToolOutput::err(format!(
            "{tool}: file not found: {}",
            display_path(path)
        ))),
        Err(e) => Err(ToolOutput::err(format!(
            "{tool}: {e}: {}",
            display_path(path)
        ))),
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_EDIT_REVALIDATION_HOOK: std::cell::RefCell<
        Option<Box<dyn FnOnce() + 'static>>,
    > = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn set_before_edit_revalidation_hook(hook: impl FnOnce() + 'static) {
    BEFORE_EDIT_REVALIDATION_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

/// Re-read the edit target just before its atomic replacement and compare it
/// with the bytes the edit was computed from. Without this check an external
/// write in the compute/commit window would be silently discarded. Tests may
/// install a hook to place a deterministic concurrent write in that window.
fn validate_edit_base(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    base_hash: [u8; 32],
    tool: &str,
) -> Result<(), String> {
    #[cfg(test)]
    if let Some(hook) = BEFORE_EDIT_REVALIDATION_HOOK.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    let bytes = load_edit_bytes(ctx, user_path, path, tool).map_err(|out| out.content)?;
    if hash_bytes(&bytes) != base_hash {
        return Err(format!(
            "{tool}: {} changed while editing; re-read it before editing it again.",
            display_path(path)
        ));
    }
    Ok(())
}

/// Read `path` for editing: directories, binaries, non-UTF-8 text and files
/// over the scan cap are refused, exactly as `edit_file` always did.
fn load_text(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    tool: &str,
) -> Result<String, ToolOutput> {
    let bytes = load_edit_bytes(ctx, user_path, path, tool)?;
    if bytes.contains(&0) {
        return Err(ToolOutput::err(format!(
            "{tool}: {} is a binary file.",
            display_path(path)
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| ToolOutput::err(format!("{tool}: {} is not UTF-8 text.", display_path(path))))
}

/// Whitespace-insensitive form of one line: indentation and every run of
/// whitespace collapse. This is only a matcher; replacement text is never
/// normalized, and a match is accepted only when it is unique.
fn normalized_line(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `(start, end)` byte offsets of each line's content, excluding its line
/// ending. Replacing `start..end` therefore cannot delete the final newline.
fn line_offsets(content: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0;
    for line in content.split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        let mut end = pos;
        if line.ends_with('\n') {
            end -= 1;
            if end > start && line.as_bytes().get(end - start - 1) == Some(&b'\r') {
                end -= 1;
            }
        }
        out.push((start, end));
    }
    out
}

/// The unique line-aligned match for `old` when whitespace is normalized.
/// Returns `(start_byte, end_byte, 1-based start_line)`. More than one match
/// is ambiguity and deliberately behaves as no fallback match.
fn unique_whitespace_match(content: &str, old: &str) -> Option<(usize, usize, usize)> {
    let wanted: Vec<String> = old.lines().map(normalized_line).collect();
    if wanted.is_empty() || wanted.iter().all(String::is_empty) {
        return None;
    }
    let lines = line_offsets(content);
    if wanted.len() > lines.len() {
        return None;
    }
    let normalized: Vec<String> = lines
        .iter()
        .map(|(start, end)| normalized_line(&content[*start..*end]))
        .collect();
    let mut found = Vec::new();
    for pos in 0..=lines.len() - wanted.len() {
        if normalized[pos..pos + wanted.len()] == wanted[..] {
            found.push(pos);
        }
    }
    let [pos] = found[..] else { return None };
    let (start, _) = lines[pos];
    let (_, end) = lines[pos + wanted.len() - 1];
    Some((start, end, pos + 1))
}

/// The most similar same-length line window, for a recovery message. The
/// score counts whitespace-normalized equal lines, with a small preference
/// for windows whose first or last line matches.
fn closest_lines(content: &str, old: &str) -> Option<(usize, usize, usize)> {
    let wanted: Vec<String> = old.lines().map(normalized_line).collect();
    if wanted.is_empty() {
        return None;
    }
    let lines = line_offsets(content);
    if lines.is_empty() {
        return None;
    }
    let normalized: Vec<String> = lines
        .iter()
        .map(|(start, end)| normalized_line(&content[*start..*end]))
        .collect();
    let width = wanted.len().min(lines.len());
    let mut best: Option<(usize, usize)> = None; // (score, pos)
    for pos in 0..=lines.len() - width {
        let mut score = normalized[pos..pos + width]
            .iter()
            .zip(&wanted[..width])
            .filter(|(have, want)| have == want && !want.is_empty())
            .count()
            * 10;
        if normalized[pos] == wanted[0] && !wanted[0].is_empty() {
            score += 3;
        }
        if normalized[pos + width - 1] == wanted[width - 1] && !wanted[width - 1].is_empty() {
            score += 2;
        }
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, pos));
        }
    }
    let (score, pos) = best?;
    (score >= 10).then_some((pos + 1, width, score / 10))
}

fn not_found_error(content: &str, path: &Path, old: &str) -> String {
    let mut msg = format!("old_string not found in {}.", display_path(path));
    if let Some((line_no, width, matched)) = closest_lines(content, old) {
        let lines = line_offsets(content);
        let end_line = line_no + width - 1;
        msg.push_str(&format!(
            "\nClosest matching lines ({} of {} whitespace-normalized lines match, lines {line_no}-{end_line}):",
            matched, width
        ));
        let shown_end = end_line.min(line_no + 7);
        for n in line_no..=shown_end {
            let (start, end) = lines[n - 1];
            let text: String = content[start..end].chars().take(180).collect();
            msg.push_str(&format!("\n{n:>6}\t{text}"));
        }
        if end_line > shown_end {
            msg.push_str("\n     …");
        }
        msg.push_str(&format!(
            "\nRecover in one step: read_file this file at offset {line_no}, then resend old_string exactly as it appears there."
        ));
    } else {
        msg.push_str(
            "\nNo whitespace-normalized line sequence is close. Re-read the file and copy the exact text to replace.",
        );
    }
    msg
}

/// Replace `old_string` with `new_string` inside `content`: exact match,
/// then a unique whitespace-normalized line match; `replace_all` semantics,
/// the file's line endings preserved. Errors carry no tool prefix; the caller
/// names the tool (and the edit index).
fn replace_in(
    content: &str,
    path: &Path,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<String, String> {
    if old_string.is_empty() {
        return Err("old_string is empty.".into());
    }
    if old_string == new_string {
        return Err("old_string and new_string are identical.".into());
    }

    // If every newline in the file is CRLF, accept plain-LF old/new strings and
    // rewrite them so the file's line endings are preserved.
    let crlf = content.contains("\r\n") && !content.replace("\r\n", "").contains('\n');
    let to_crlf = |s: &str| {
        (crlf && s.contains('\n') && !s.contains("\r\n")).then(|| s.replace('\n', "\r\n"))
    };
    let old = to_crlf(old_string).unwrap_or_else(|| old_string.to_string());
    let new = to_crlf(new_string).unwrap_or_else(|| new_string.to_string());

    let count = content.matches(&old).count();
    if count == 0 {
        if !replace_all {
            if let Some((start, end, _line)) = unique_whitespace_match(content, &old) {
                return Ok(format!("{}{}{}", &content[..start], new, &content[end..]));
            }
        }
        return Err(not_found_error(content, path, &old));
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "old_string occurs {count} times in {}; include more surrounding lines to make it unique, or set replace_all to true.",
            display_path(path)
        ));
    }
    Ok(if replace_all {
        content.replace(&old, &new)
    } else {
        content.replacen(&old, &new, 1)
    })
}

/// Pure version of an edit: (old content, new content). `Err` is the user-facing error.
fn apply_edit(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    args: &Value,
) -> Result<(String, String), ToolOutput> {
    let old_string = args
        .get("old_string")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let new_string = args
        .get("new_string")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = load_text(ctx, user_path, path, "edit_file")?;
    let new_content = replace_in(&content, path, old_string, new_string, replace_all)
        .map_err(|e| ToolOutput::err(format!("edit_file: {e}")))?;
    Ok((content, new_content))
}

// ------------------------------------------------------------------------- multi_edit

struct MultiEdit;

/// Pure version of a multi_edit: every `edits[i]` applied to the in-memory
/// content in order. `Err` names the failing edit's index.
fn apply_multi(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    args: &Value,
) -> Result<(String, String), ToolOutput> {
    let Some(edits) = args.get("edits").and_then(Value::as_array) else {
        return Err(ToolOutput::err(
            "multi_edit: missing required argument `edits` (an array).",
        ));
    };
    if edits.is_empty() {
        return Err(ToolOutput::err("multi_edit: `edits` is empty."));
    }
    let content = load_text(ctx, user_path, path, "multi_edit")?;
    let mut current = content.clone();
    for (i, edit) in edits.iter().enumerate() {
        let old_string = edit
            .get("old_string")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolOutput::err(format!("multi_edit: edit {i}: missing `old_string`."))
            })?;
        let new_string = edit
            .get("new_string")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolOutput::err(format!("multi_edit: edit {i}: missing `new_string`."))
            })?;
        let replace_all = edit
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        current = replace_in(&current, path, old_string, new_string, replace_all)
            .map_err(|e| ToolOutput::err(format!("multi_edit: edit {i}: {e}")))?;
    }
    Ok((content, current))
}

#[async_trait::async_trait]
impl Tool for MultiEdit {
    fn effects(&self, args: &Value) -> Effects {
        Effects::writes_to(write_target(args))
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "multi_edit".into(),
            description: "Apply several edit_file replacements to one file in order, all or nothing (a failure \
                names the edit's index)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": {"type": "string"},
                                "new_string": {"type": "string"},
                                "replace_all": {"type": "boolean"}
                            },
                            "required": ["old_string", "new_string"]
                        },
                        "minItems": 1
                    }
                },
                "required": ["path", "edits"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<String> {
        let p = args.get("path")?.as_str()?;
        let path = resolve(&ctx.cwd, p).ok()?;
        let (old, new) = apply_multi(ctx, p, &path, args).ok()?;
        let diff = unified_diff(&path, &old, &new);
        remember_text_plan(ctx, &path, &old, &new, &diff);
        Some(diff)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(p) = args.get("path").and_then(Value::as_str) else {
            return ToolOutput::err("multi_edit: missing required argument `path`.");
        };
        let path = match resolve(&ctx.cwd, p) {
            Ok(path) => path,
            Err(e) => return ToolOutput::err(format!("multi_edit: {e}")),
        };
        if let Some(msg) = sandbox_denied(ctx, p, &path, "multi_edit") {
            return ToolOutput::err(msg);
        }
        if let Err(e) = check_precision_edit(&ctx.file_ledger, "multi_edit", &path) {
            return ToolOutput::err(e);
        }
        let (new, diff, base_hash) = match approved_text_plan("multi_edit", ctx, p, &path) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return e,
            None => {
                let (old, new) = match apply_multi(ctx, p, &path, &args) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                {
                    let base_hash = hash_bytes(old.as_bytes());
                    let diff = unified_diff(&path, &old, &new);
                    (new, diff, base_hash)
                }
            }
        };
        if let Err(message) = validate_edit_base(ctx, p, &path, base_hash, "multi_edit") {
            return ToolOutput::err(message);
        }
        if let Err(e) = commit_bytes(ctx, p, &path, new.as_bytes()) {
            return ToolOutput::err(format!("multi_edit: {e}: {}", display_path(&path)));
        }
        ctx.file_ledger.note(&path);
        let n = args
            .get("edits")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        ToolOutput {
            content: format!("Applied {n} edits to {}.", display_path(&path)),
            display: (!diff.is_empty()).then_some(diff),
            ..ToolOutput::default()
        }
    }
}

// ------------------------------------------------------------------------- edit_range

struct EditRange;

/// Pure version of an edit_range: (old content, new content). `Err` is the
/// user-facing error without the tool prefix.
fn apply_range(
    content: &str,
    path: &Path,
    start_re: &regex::Regex,
    start_near: usize,
    end_re: &regex::Regex,
    end_near: Option<usize>,
    new_text: &str,
) -> Result<String, String> {
    // (byte_start, byte_end) of each line, terminator included.
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    for l in content.split_inclusive('\n') {
        bounds.push((pos, pos + l.len()));
        pos += l.len();
    }
    if content.is_empty() {
        return Err(format!("{} is empty.", display_path(path)));
    }
    let line = |i: usize| content[bounds[i].0..bounds[i].1].trim_end_matches(['\r', '\n']);

    let start = bounds
        .iter()
        .enumerate()
        .filter(|(i, _)| start_re.is_match(line(*i)))
        .map(|(i, _)| i)
        .min_by_key(|i| (i + 1).abs_diff(start_near))
        .ok_or_else(|| format!("start_regex matches no line of {}.", display_path(path)))?;
    let anchor = end_near.unwrap_or(start + 1);
    let end = bounds
        .iter()
        .enumerate()
        .skip(start)
        .filter(|(i, _)| end_re.is_match(line(*i)))
        .map(|(i, _)| i)
        .min_by_key(|i| (i + 1).abs_diff(anchor))
        .ok_or_else(|| {
            format!(
                "end_regex matches no line at or after line {} of {}.",
                start + 1,
                display_path(path)
            )
        })?;

    let from = bounds[start].0;
    let to = bounds[end].1;
    let at_eof = to == content.len();
    let had_nl = content[..to].ends_with('\n');
    let crlf = content.contains("\r\n") && !content.replace("\r\n", "").contains('\n');
    let mut text = new_text.to_string();
    if crlf && text.contains('\n') && !text.contains("\r\n") {
        text = text.replace('\n', "\r\n");
    }
    if at_eof && !had_nl {
        // The replaced tail had no newline; keep the file unterminated.
        text = text.trim_end_matches(['\r', '\n']).to_string();
    } else if !text.is_empty() && !text.ends_with('\n') {
        text.push_str(if crlf { "\r\n" } else { "\n" });
    }
    Ok(format!("{}{}{}", &content[..from], text, &content[to..]))
}

#[async_trait::async_trait]
impl Tool for EditRange {
    fn effects(&self, args: &Value) -> Effects {
        Effects::writes_to(write_target(args))
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_range".into(),
            description: "Replace a range of lines in a text file. `start_regex` picks the line \
                closest to `start_near_line`, then `end_regex` picks the match closest to \
                `end_near_line` at or after the start; the inclusive range is replaced by \
                `new_text`. Regexes match against single lines, so this stays correct when \
                line numbers drift. The approval prompt shows the resulting diff."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root or absolute."},
                    "start_regex": {"type": "string", "description": "Matches the first line of the range (single-line regex)."},
                    "start_near_line": {"type": "integer", "description": "1-based hint for the start match (default: first match)."},
                    "end_regex": {"type": "string", "description": "Matches the last line of the range, at or after the start (single-line regex)."},
                    "end_near_line": {"type": "integer", "description": "1-based hint for the end match (default: first match after the start)."},
                    "new_text": {"type": "string", "description": "Text replacing the whole inclusive range."}
                },
                "required": ["path", "start_regex", "end_regex", "new_text"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<String> {
        let p = args.get("path")?.as_str()?;
        let path = resolve(&ctx.cwd, p).ok()?;
        let (old, new) = apply_range_args(ctx, p, &path, args).ok()?;
        let diff = unified_diff(&path, &old, &new);
        remember_text_plan(ctx, &path, &old, &new, &diff);
        Some(diff)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(p) = args.get("path").and_then(Value::as_str) else {
            return ToolOutput::err("edit_range: missing required argument `path`.");
        };
        let path = match resolve(&ctx.cwd, p) {
            Ok(path) => path,
            Err(e) => return ToolOutput::err(format!("edit_range: {e}")),
        };
        if let Some(msg) = sandbox_denied(ctx, p, &path, "edit_range") {
            return ToolOutput::err(msg);
        }
        if let Err(e) = ctx.file_ledger.check("edit_range", &path) {
            return ToolOutput::err(e);
        }
        let (new, diff, base_hash) = match approved_text_plan("edit_range", ctx, p, &path) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return e,
            None => {
                let (old, new) = match apply_range_args(ctx, p, &path, &args) {
                    Ok(v) => v,
                    Err(e) => return e,
                };
                {
                    let base_hash = hash_bytes(old.as_bytes());
                    let diff = unified_diff(&path, &old, &new);
                    (new, diff, base_hash)
                }
            }
        };
        if let Err(message) = validate_edit_base(ctx, p, &path, base_hash, "edit_range") {
            return ToolOutput::err(message);
        }
        if let Err(e) = commit_bytes(ctx, p, &path, new.as_bytes()) {
            return ToolOutput::err(format!("edit_range: {e}: {}", display_path(&path)));
        }
        ctx.file_ledger.note(&path);
        ToolOutput {
            content: format!("Edited {}.", display_path(&path)),
            display: (!diff.is_empty()).then_some(diff),
            ..ToolOutput::default()
        }
    }
}

/// Shared argument handling for `EditRange::preview` and `run`.
fn apply_range_args(
    ctx: &ToolCtx,
    user_path: &str,
    path: &Path,
    args: &Value,
) -> Result<(String, String), ToolOutput> {
    let missing =
        |name: &str| ToolOutput::err(format!("edit_range: missing required argument `{name}`."));
    let Some(start_src) = args.get("start_regex").and_then(Value::as_str) else {
        return Err(missing("start_regex"));
    };
    let Some(end_src) = args.get("end_regex").and_then(Value::as_str) else {
        return Err(missing("end_regex"));
    };
    let Some(new_text) = args.get("new_text").and_then(Value::as_str) else {
        return Err(missing("new_text"));
    };
    if start_src.contains('\n') || end_src.contains('\n') {
        return Err(ToolOutput::err(
            "edit_range: regexes must match single lines.",
        ));
    }
    let start_re = regex::Regex::new(start_src)
        .map_err(|e| ToolOutput::err(format!("edit_range: invalid start_regex: {e}")))?;
    let end_re = regex::Regex::new(end_src)
        .map_err(|e| ToolOutput::err(format!("edit_range: invalid end_regex: {e}")))?;
    let near = |name: &str| -> Result<Option<usize>, ToolOutput> {
        match int_arg(args, name) {
            None => Ok(None),
            Some(n) if n >= 1 => Ok(Some(n as usize)),
            Some(n) => Err(ToolOutput::err(format!(
                "edit_range: {name} must be at least 1, got {n}."
            ))),
        }
    };
    let start_near = near("start_near_line")?.unwrap_or(1);
    let end_near = near("end_near_line")?;
    let content = load_text(ctx, user_path, path, "edit_range")?;
    let new = apply_range(
        &content, path, &start_re, start_near, &end_re, end_near, new_text,
    )
    .map_err(|e| ToolOutput::err(format!("edit_range: {e}")))?;
    Ok((content, new))
}

// ------------------------------------------------------------------------- apply_patch

struct ApplyPatch;

/// The writes a parsed patch would make: `(user path, resolved path)` plus
/// the computed new content. Everything is validated before anything writes.
#[derive(Clone)]
enum Planned {
    Write { bytes: Vec<u8> },
    Create { bytes: Vec<u8> },
    Delete,
}

#[derive(Clone)]
struct PlannedFile {
    user_path: String,
    path: PathBuf,
    /// Hash of the bytes the plan was computed from; None means creation of a
    /// file that did not exist at preview time.
    base_hash: Option<[u8; 32]>,
    /// Bytes the preview diff was computed from; None for a new file.
    base: Option<Vec<u8>>,
    plan: Planned,
}

/// How a file was first touched by a patch, for files named more than once.
#[derive(Clone, Copy)]
enum Touched {
    /// Updated; planned at this index. Later updates fold into it.
    Updated(usize),
    Added,
    Deleted,
}

impl Touched {
    fn verb(self) -> &'static str {
        match self {
            Touched::Updated(_) => "update",
            Touched::Added => "add",
            Touched::Deleted => "delete",
        }
    }
}

fn change_verb(change: &super::patch::Change) -> &'static str {
    match change {
        super::patch::Change::Update(_) => "update",
        super::patch::Change::Create(_) => "add",
        super::patch::Change::Delete => "delete",
    }
}

/// One key per file however a patch spells it (`f.txt`, `./f.txt`, an
/// absolute path, a symlink to it): the canonical path, or for a file that
/// does not exist yet its canonical parent plus its name.
fn patch_key(path: &Path) -> PathBuf {
    if let Ok(p) = crate::winpath::canonicalize(path) {
        return p;
    }
    let lexical: PathBuf = path.components().collect();
    match (lexical.parent(), lexical.file_name()) {
        (Some(parent), Some(name)) => crate::winpath::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or(lexical),
        _ => lexical,
    }
}

/// Parse `args` and compute every file's outcome without writing. Also the
/// preview's source of truth, so what the approver sees is what runs.
///
/// A file may have several update sections: they are applied in order to one
/// in-memory buffer, so every one of them lands. Any other repeat (add then
/// update, anything after a delete, a second add) is refused.
fn plan_patch(ctx: &ToolCtx, args: &Value) -> Result<Vec<PlannedFile>, ToolOutput> {
    let Some(text) = args.get("patch").and_then(Value::as_str) else {
        return Err(ToolOutput::err(
            "apply_patch: missing required argument `patch`.",
        ));
    };
    let files =
        super::patch::parse(text).map_err(|e| ToolOutput::err(format!("apply_patch: {e}")))?;
    let mut planned: Vec<PlannedFile> = Vec::with_capacity(files.len());
    let mut touched: HashMap<PathBuf, Touched> = HashMap::new();
    for file in &files {
        let path = resolve(&ctx.cwd, &file.path)
            .map_err(|e| ToolOutput::err(format!("apply_patch: {e}")))?;
        if let Some(msg) = sandbox_denied(ctx, &file.path, &path, "apply_patch") {
            return Err(ToolOutput::err(msg));
        }
        let key = patch_key(&path);
        match (touched.get(&key).copied(), &file.change) {
            (None, _) => {}
            (Some(Touched::Updated(i)), super::patch::Change::Update(_)) => {
                let Planned::Write { bytes } = &planned[i].plan else {
                    unreachable!("an updated file is planned as a write");
                };
                // Earlier sections produced this text from UTF-8 text.
                let old = String::from_utf8_lossy(bytes).into_owned();
                let new = super::patch::apply(&file.path, &old, &file.change)
                    .map_err(|e| ToolOutput::err(format!("apply_patch: {e}")))?;
                planned[i].plan = Planned::Write {
                    bytes: new.into_bytes(),
                };
                continue;
            }
            (Some(first), change) => {
                return Err(ToolOutput::err(format!(
                    "apply_patch: {} appears more than once in this patch ({}, then {}). Only \
                     repeated updates of one file are combined; merge these sections into one.",
                    display_path(&path),
                    first.verb(),
                    change_verb(change)
                )));
            }
        }
        touched.insert(
            key,
            match &file.change {
                super::patch::Change::Update(_) => Touched::Updated(planned.len()),
                super::patch::Change::Create(_) => Touched::Added,
                super::patch::Change::Delete => Touched::Deleted,
            },
        );
        match &file.change {
            super::patch::Change::Create(lines) => {
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(ToolOutput::err(format!(
                            "apply_patch: {} is a symlink; Add File never creates through a symlink.",
                            display_path(&path)
                        )));
                    }
                    Ok(_) => {
                        return Err(ToolOutput::err(format!(
                            "apply_patch: {} already exists.",
                            display_path(&path)
                        )));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(ToolOutput::err(format!(
                            "apply_patch: could not inspect {}: {e}",
                            display_path(&path)
                        )));
                    }
                }
                planned.push(PlannedFile {
                    user_path: file.path.clone(),
                    path,
                    base_hash: None,
                    base: None,
                    plan: Planned::Create {
                        bytes: super::patch::created(lines).into_bytes(),
                    },
                });
            }
            super::patch::Change::Delete => {
                if let Err(e) = ctx.file_ledger.check("apply_patch", &path) {
                    return Err(ToolOutput::err(e));
                }
                if !path.exists() {
                    return Err(ToolOutput::err(format!(
                        "apply_patch: file not found: {}",
                        display_path(&path)
                    )));
                }
                // Restoring a deleted file after a later file fails needs its
                // whole contents in memory; above the cap it would come back
                // truncated, so it must be deleted on its own.
                if files.len() > 1 && fs::metadata(&path).is_ok_and(|m| m.len() > MAX_SCAN_BYTES) {
                    return Err(ToolOutput::err(format!(
                        "apply_patch: {} is larger than 8 MiB and could not be restored if \
                         another file in this patch failed. Delete it in a patch of its own.",
                        display_path(&path)
                    )));
                }
                let Some(base_hash) = content_hash(&path) else {
                    return Err(ToolOutput::err(format!(
                        "apply_patch: could not hash {} before deleting it.",
                        display_path(&path)
                    )));
                };
                let base = super::safeio::read_capped(&path, MAX_SCAN_BYTES).ok();
                planned.push(PlannedFile {
                    user_path: file.path.clone(),
                    path,
                    base_hash: Some(base_hash),
                    base,
                    plan: Planned::Delete,
                });
            }
            super::patch::Change::Update(_) => {
                if let Err(e) = check_precision_edit(&ctx.file_ledger, "apply_patch", &path) {
                    return Err(ToolOutput::err(e));
                }
                let old = load_text(ctx, &file.path, &path, "apply_patch")?;
                let new = super::patch::apply(&file.path, &old, &file.change)
                    .map_err(|e| ToolOutput::err(format!("apply_patch: {e}")))?;
                planned.push(PlannedFile {
                    user_path: file.path.clone(),
                    path,
                    base_hash: Some(hash_bytes(old.as_bytes())),
                    base: Some(old.into_bytes()),
                    plan: Planned::Write {
                        bytes: new.into_bytes(),
                    },
                });
            }
        }
    }
    Ok(planned)
}

/// Every input file must still have the bytes the cached patch plan used.
/// Creation is freshness-checked too: a file that appeared since approval is
/// not overwritten.
fn validate_patch_plan(ctx: &ToolCtx, planned: &[PlannedFile]) -> Result<(), ToolOutput> {
    for file in planned {
        match file.base_hash {
            Some(hash) => {
                if let Err(e) = ctx.file_ledger.check("apply_patch", &file.path) {
                    let unread_precision_write =
                        e.ends_with("read it first.") && matches!(file.plan, Planned::Write { .. });
                    if !unread_precision_write {
                        return Err(ToolOutput::err(e));
                    }
                }
                if content_hash(&file.path) != Some(hash) {
                    return Err(changed_after_approval("apply_patch", &file.path));
                }
            }
            None => match fs::symlink_metadata(&file.path) {
                Ok(_) => return Err(changed_after_approval("apply_patch", &file.path)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(ToolOutput::err(format!(
                        "apply_patch: could not inspect {} after approval: {e}",
                        display_path(&file.path)
                    )));
                }
            },
        }
    }
    Ok(())
}

fn remember_patch_plan(ctx: &ToolCtx, planned: &[PlannedFile]) {
    remember_plan(ctx, planned.to_vec());
}

fn approved_patch_plan(ctx: &ToolCtx) -> Option<Result<Vec<PlannedFile>, ToolOutput>> {
    let plan: Vec<PlannedFile> = take_plan(ctx)?;
    Some(validate_patch_plan(ctx, &plan).map(|()| plan))
}

/// The approval preview: one section per touched file.
fn render_patch_preview(_ctx: &ToolCtx, planned: &[PlannedFile]) -> String {
    let mut out = String::new();
    for file in planned {
        if !out.is_empty() {
            out.push('\n');
        }
        match &file.plan {
            Planned::Delete => {
                let old = String::from_utf8_lossy(file.base.as_deref().unwrap_or(&[]));
                out.push_str(&unified_diff(&file.path, &old, ""));
            }
            Planned::Write { bytes } | Planned::Create { bytes } => {
                let new = String::from_utf8_lossy(bytes);
                match &file.base {
                    None => {
                        out.push_str(&format!(
                            "new file: {}\n{}",
                            display_path(&file.path),
                            head(&new, 30)
                        ));
                    }
                    Some(base) => {
                        let old = String::from_utf8_lossy(base);
                        out.push_str(&unified_diff(&file.path, &old, &new));
                    }
                }
            }
        }
    }
    out
}

fn patch_preview(ctx: &ToolCtx, args: &Value) -> Option<String> {
    let planned = plan_patch(ctx, args).ok()?;
    remember_patch_plan(ctx, &planned);
    Some(render_patch_preview(ctx, &planned))
}

#[async_trait::async_trait]
impl Tool for ApplyPatch {
    fn effects(&self, args: &Value) -> Effects {
        let paths = super::patch::paths(args.get("patch").and_then(Value::as_str).unwrap_or(""));
        if paths.is_empty() {
            // Nothing parseable names a file: assume it may write anywhere,
            // so it runs alone under the full writer lease.
            return Effects::default();
        }
        Effects::writes_to(paths.into_iter().map(PathBuf::from).collect())
    }

    /// Its paths come from `patch`, so a probe of its effects without one
    /// would see a read: it writes the files the patch names.
    fn kind(&self) -> super::ToolKind {
        super::ToolKind::FileWrite
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "Apply a unified diff (multi-file, small fuzz allowed) or a `*** Begin Patch` patch \
                (Update/Add/Delete File sections). All hunks are checked before anything is written."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "patch": {"type": "string"}
                },
                "required": ["patch"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn summary(&self, args: &Value) -> String {
        let paths = args
            .get("patch")
            .and_then(Value::as_str)
            .map(super::patch::paths)
            .unwrap_or_default();
        match paths.len() {
            0 => String::new(),
            1 => paths[0].clone(),
            n => format!("{} (+{} more)", paths[0], n - 1),
        }
    }

    fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<String> {
        patch_preview(ctx, args)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let planned = match approved_patch_plan(ctx) {
            Some(Ok(p)) => p,
            Some(Err(e)) => return e,
            None => match plan_patch(ctx, &args) {
                Ok(p) => p,
                Err(e) => return e,
            },
        };
        let preview = render_patch_preview(ctx, &planned);
        // Snapshot every file for rollback before the first write; a file
        // that cannot be snapshotted whole stops the patch before anything
        // changes. A failure after some commits restores them best-effort.
        let mut snapshots = Vec::with_capacity(planned.len());
        if planned.len() > 1 {
            for file in &planned {
                match super::safeio::read_capped(&file.path, MAX_SCAN_BYTES) {
                    Ok(bytes) if bytes.len() as u64 > MAX_SCAN_BYTES => {
                        return ToolOutput::err(format!(
                            "apply_patch: {} is larger than 8 MiB and could not be restored if \
                             another file in this patch failed; nothing was changed.",
                            display_path(&file.path)
                        ));
                    }
                    Ok(bytes) => snapshots.push(Some(bytes)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => snapshots.push(None),
                    Err(e) => {
                        return ToolOutput::err(format!(
                            "apply_patch: {e}: {} (nothing was changed)",
                            display_path(&file.path)
                        ));
                    }
                }
            }
        }
        let mut done: Vec<(PathBuf, String, Option<Vec<u8>>)> = Vec::new();
        for (i, file) in planned.iter().enumerate() {
            let before = snapshots.get_mut(i).and_then(Option::take);
            let commit_error =
                |e: std::io::Error| format!("apply_patch: {e}: {}", display_path(&file.path));
            let result: Result<(), String> = match &file.plan {
                Planned::Write { bytes } => {
                    if let Some(base_hash) = file.base_hash {
                        if let Err(message) = validate_edit_base(
                            ctx,
                            &file.user_path,
                            &file.path,
                            base_hash,
                            "apply_patch",
                        ) {
                            Err(message)
                        } else {
                            commit_bytes(ctx, &file.user_path, &file.path, bytes)
                                .map_err(commit_error)
                        }
                    } else {
                        commit_bytes(ctx, &file.user_path, &file.path, bytes).map_err(commit_error)
                    }
                }
                Planned::Create { bytes } => {
                    commit_create(ctx, &file.user_path, &file.path, bytes).map_err(commit_error)
                }
                Planned::Delete => {
                    commit_delete(ctx, &file.user_path, &file.path).map_err(commit_error)
                }
            };
            if let Err(message) = result {
                for (path, user_path, old) in done.iter().rev() {
                    match old {
                        Some(bytes) => {
                            let _ = commit_bytes(ctx, user_path, path, bytes);
                        }
                        None => {
                            let _ = commit_delete(ctx, user_path, path);
                        }
                    }
                }
                return ToolOutput {
                    content: if done.is_empty() {
                        message
                    } else {
                        format!("{message} (earlier files were restored)")
                    },
                    is_error: true,
                    changed: !done.is_empty(),
                    ..ToolOutput::default()
                };
            }
            done.push((file.path.clone(), file.user_path.clone(), before));
        }
        for file in &planned {
            ctx.file_ledger.note(&file.path);
        }
        let names = planned
            .iter()
            .map(|f| display_path(&f.path))
            .collect::<Vec<_>>()
            .join(", ");
        ToolOutput {
            content: format!("Patched {} file(s): {names}.", planned.len()),
            display: (!preview.is_empty()).then_some(preview),
            ..ToolOutput::default()
        }
    }
}

// ------------------------------------------------------------------------------- misc

pub fn register(r: &mut Registry) {
    r.add(Box::new(ReadFile));
    r.add(Box::new(ListDir));
    r.add(Box::new(WriteFile));
    r.add(Box::new(EditFile));
    r.add(Box::new(MultiEdit));
    r.add(Box::new(EditRange));
    r.add(Box::new(ApplyPatch));
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_apply_patch_naming_no_file_schedules_alone() {
        use crate::tools::{Concurrency, Tool};
        let none = ApplyPatch.concurrency(&serde_json::json!({"patch": "not a patch"}));
        assert!(matches!(none, Concurrency::Barrier));
        let one = ApplyPatch.concurrency(&serde_json::json!({
            "patch": "*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch\n"
        }));
        assert!(matches!(one, Concurrency::WriteFs(_)));
    }
    use super::*;

    #[cfg(unix)]
    #[test]
    fn read_rejects_fifo_without_waiting_for_a_writer() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let read_path = path.clone();
        let worker = std::thread::spawn(move || {
            tx.send(open_regular(&read_path).is_err()).unwrap();
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(2));
        if result.is_err() {
            use std::os::unix::fs::OpenOptionsExt;
            let _writer = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path);
            worker.join().unwrap();
            panic!("read_file blocked opening a FIFO");
        }
        assert!(result.unwrap());
        worker.join().unwrap();
    }

    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx {
            cwd: dir.to_path_buf(),
            cancel: CancellationToken::new(),
            ..Default::default()
        }
    }

    fn run(tool: &dyn Tool, args: Value, dir: &Path) -> ToolOutput {
        futures::executor::block_on(tool.run(args, &ctx(dir)))
    }

    fn run_ctx(tool: &dyn Tool, args: Value, ctx: &ToolCtx) -> ToolOutput {
        futures::executor::block_on(tool.run(args, ctx))
    }

    /// A `read_file` that primes the ledger, as the real flow would.
    fn prime(ctx: &ToolCtx, path: &str) {
        let out = run_ctx(&ReadFile, json!({"path": path}), ctx);
        assert!(!out.is_error, "{}", out.content);
    }

    #[test]
    fn read_caps_output_at_whole_lines_and_says_where_to_continue() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=2000)
            .map(|i| format!("line number {i:05} padding padding\n"))
            .collect();
        std::fs::write(dir.path().join("big.txt"), body).unwrap();
        let out = run(&ReadFile, json!({"path": "big.txt"}), dir.path());
        assert!(!out.is_error);
        let cap = crate::limits::get("read_file_bytes").unwrap();
        assert!(out.content.len() < cap + 200, "{}", out.content.len());
        let last = out.content.lines().last().unwrap();
        assert!(
            last.contains("output capped at") && last.contains("use offset"),
            "{last}"
        );
        // Continuing from the given offset picks up the next whole line.
        let next: u64 = last
            .rsplit("use offset ")
            .next()
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let out = run(
            &ReadFile,
            json!({"path": "big.txt", "offset": next}),
            dir.path(),
        );
        assert!(
            out.content
                .starts_with(&format!("{next:>6}\tline number {next:05}")),
            "{}",
            &out.content[..60]
        );
    }

    #[test]
    fn read_numbering_paging_and_long_lines() {
        let dir = tempfile::tempdir().unwrap();
        let long = "y".repeat(2500);
        std::fs::write(
            dir.path().join("f.txt"),
            format!("one\ntwo\n{long}\nfour\n"),
        )
        .unwrap();

        let out = run(&ReadFile, json!({"path": "f.txt"}), dir.path());
        assert!(!out.is_error);
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(lines[0], "     1\tone");
        assert_eq!(lines[1], "     2\ttwo");
        assert_eq!(lines[2].chars().count(), 6 + 1 + 2000 + 1); // prefix + 2000 + ellipsis
        assert_eq!(lines[3], "     4\tfour");

        let out = run(
            &ReadFile,
            json!({"path": "f.txt", "offset": 3, "limit": 1}),
            dir.path(),
        );
        assert!(out.content.starts_with("     3\t"));
        assert!(out.content.contains("(1 more lines below"));
        assert!(out.content.contains("use offset 4"));

        let out = run(
            &ReadFile,
            json!({"path": "f.txt", "offset": 99}),
            dir.path(),
        );
        assert!(out.is_error);
        assert!(out.content.contains("past the end") && out.content.contains("4 lines"));

        assert!(run(&ReadFile, json!({"path": "f.txt", "offset": 0}), dir.path()).is_error);
        assert!(run(&ReadFile, json!({"path": "f.txt", "limit": 0}), dir.path()).is_error);
    }

    #[test]
    fn read_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin"), b"hi\0there").unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("empty"), "").unwrap();

        let out = run(&ReadFile, json!({"path": "missing.txt"}), dir.path());
        assert!(out.is_error && out.content.contains("not found"));
        assert!(run(&ReadFile, json!({}), dir.path()).is_error);
        let out = run(&ReadFile, json!({"path": "bin"}), dir.path());
        assert!(out.is_error && out.content.contains("binary"));
        let out = run(&ReadFile, json!({"path": "d"}), dir.path());
        assert!(out.is_error && out.content.contains("directory"));
        let out = run(&ReadFile, json!({"path": "empty"}), dir.path());
        assert!(!out.is_error && out.content.contains("empty"));

        #[cfg(unix)]
        if std::path::Path::new("/dev/zero").exists() {
            let out = run(&ReadFile, json!({"path": "/dev/zero"}), dir.path());
            assert!(
                out.is_error && out.content.contains("regular"),
                "{}",
                out.content
            );
        }
    }

    #[test]
    fn list_dir_sorted_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("zed")).unwrap();
        std::fs::write(dir.path().join("beta"), b"b").unwrap();
        std::fs::write(dir.path().join("alpha"), b"a").unwrap();
        let out = run(&ListDir, json!({}), dir.path());
        assert!(!out.is_error);
        assert_eq!(
            out.content.lines().collect::<Vec<_>>(),
            ["alpha", "beta", "zed/"]
        );

        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        for i in 0..505 {
            std::fs::write(sub.join(format!("{i:03}")), b"x").unwrap();
        }
        let out = run(&ListDir, json!({"path": "sub"}), dir.path());
        assert!(!out.is_error);
        assert_eq!(out.content.lines().count(), 501); // 500 entries + note
        assert!(out.content.contains("(5 more entries)"));
        let out = run(&ListDir, json!({"path": "sub", "limit": 2}), dir.path());
        assert!(!out.is_error);
        assert_eq!(out.content.lines().count(), 3);
        assert!(
            out.content.contains("(503 more entries; raise limit"),
            "{}",
            out.content
        );

        assert!(run(&ListDir, json!({"path": "nope"}), dir.path()).is_error);
        assert!(run(&ListDir, json!({"path": "alpha"}), dir.path()).is_error);
    }

    #[test]
    fn write_creates_and_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let args = json!({"path": "a/b/new.txt", "content": "one\ntwo\n"});
        let preview = WriteFile.preview(&args, &c).unwrap();
        assert!(preview.starts_with("new file: "));
        assert!(preview.ends_with("a/b/new.txt\none\ntwo"));
        assert!(!dir.path().join("a").exists()); // preview has no side effects

        let out = run_ctx(&WriteFile, args, &c);
        assert!(!out.is_error);
        assert!(out.content.contains("2 lines") && out.content.contains("a/b/new.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b/new.txt")).unwrap(),
            "one\ntwo\n"
        );

        // The created file was recorded, so overwriting it is allowed.
        let args = json!({"path": "a/b/new.txt", "content": "one\ntwo\nthree\n"});
        let out = run_ctx(&WriteFile, args, &c);
        let display = out.display.unwrap();
        assert!(display.contains("--- a/") && display.contains("new.txt"));
        assert!(display.contains("+++ b/") && display.contains("+three"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b/new.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert!(WriteFile.needs_approval(&json!({"path": "a/b/new.txt", "content": "x"})));

        let out = run(&WriteFile, json!({"path": "a/b"}), dir.path()); // path is a directory
        assert!(out.is_error);
    }

    #[test]
    fn write_approval_previews_hide_protected_existing_contents() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("ordinary.txt"), "ordinary old\n").unwrap();
        let ordinary = WriteFile
            .preview(
                &json!({"path": "ordinary.txt", "content": "ordinary new\n"}),
                &c,
            )
            .unwrap();
        assert!(ordinary.contains("-ordinary old"), "{ordinary}");

        std::fs::write(dir.path().join(".env"), "old workspace secret\n").unwrap();
        let secret = WriteFile
            .preview(&json!({"path": ".env", "content": "replacement\n"}), &c)
            .unwrap();
        assert!(secret.contains("overwrites existing file"), "{secret}");
        assert!(secret.contains("bytes"), "{secret}");
        assert!(secret.contains("replacement"), "{secret}");
        assert!(!secret.contains("old workspace secret"), "{secret}");
        let evidence = crate::classifier::file_change(".env", true, &secret, Some("replacement\n"));
        assert!(!evidence.contains("old workspace secret"), "{evidence}");

        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("notes.txt");
        std::fs::write(&target, "outside old content\n").unwrap();
        let abs = target.to_str().unwrap();
        let out = WriteFile
            .preview(&json!({"path": abs, "content": "replacement\n"}), &c)
            .unwrap();
        assert!(out.contains("overwrites existing file"), "{out}");
        assert!(out.contains("replacement"), "{out}");
        assert!(!out.contains("outside old content"), "{out}");

        // An explicitly writable additional root is part of the workspace for
        // file tools, so its preview keeps the ordinary diff.
        let mut extra_ctx = ctx(dir.path());
        extra_ctx.sandbox = std::sync::Arc::new(crate::sandbox::Policy {
            writable: vec![outside.path().to_path_buf()],
            ..Default::default()
        });
        let extra = WriteFile
            .preview(
                &json!({"path": abs, "content": "replacement\n"}),
                &extra_ctx,
            )
            .unwrap();
        assert!(extra.contains("-outside old content"), "{extra}");

        #[cfg(unix)]
        {
            let link_target = outside.path().join("linked.txt");
            std::fs::write(&link_target, "linked old content\n").unwrap();
            std::os::unix::fs::symlink(&link_target, dir.path().join("alias.txt")).unwrap();
            let aliased = WriteFile
                .preview(
                    &json!({"path": "alias.txt", "content": "replacement\n"}),
                    &c,
                )
                .unwrap();
            assert!(aliased.contains("overwrites existing file"), "{aliased}");
            assert!(!aliased.contains("linked old content"), "{aliased}");

            let dangling = outside.path().join("made-later.txt");
            std::os::unix::fs::symlink(&dangling, dir.path().join("dangling.txt")).unwrap();
            assert!(write_preview_protected(
                &c,
                &dir.path().join("dangling.txt")
            ));
        }
    }

    #[test]
    fn edit_cases() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("e.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma\nbeta\n").unwrap();
        prime(&c, "e.txt");

        let args = json!({"path": "e.txt", "old_string": "gamma", "new_string": "GAMMA"});
        let preview = EditFile.preview(&args, &c).unwrap();
        assert!(preview.contains("-gamma") && preview.contains("+GAMMA"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\nbeta\ngamma\nbeta\n"
        ); // no side effects

        let out = run_ctx(&EditFile, args, &c);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\nbeta\nGAMMA\nbeta\n"
        );

        let out = run_ctx(
            &EditFile,
            json!({"path": "e.txt", "old_string": "beta", "new_string": "x"}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("2 times") && out.content.contains("replace_all")
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\nbeta\nGAMMA\nbeta\n"
        );

        let out = run_ctx(
            &EditFile,
            json!({"path": "e.txt", "old_string": "beta\nGAMMA\n", "new_string": "two\nGAMMA\n"}),
            &c,
        );
        assert!(!out.is_error);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\ntwo\nGAMMA\nbeta\n"
        );

        let out = run_ctx(
            &EditFile,
            json!({"path": "e.txt", "old_string": "nope", "new_string": "x"}),
            &c,
        );
        assert!(out.is_error && out.content.contains("not found"));
        let out = run_ctx(
            &EditFile,
            json!({"path": "e.txt", "old_string": "beta", "new_string": "beta"}),
            &c,
        );
        assert!(out.is_error && out.content.contains("identical"));
        assert!(
            run_ctx(
                &EditFile,
                json!({"path": "e.txt", "old_string": "", "new_string": "x"}),
                &c
            )
            .is_error
        );
        assert!(
            run_ctx(
                &EditFile,
                json!({"path": "no.txt", "old_string": "a", "new_string": "b"}),
                &c
            )
            .is_error
        );

        let out = run_ctx(
            &EditFile,
            json!({"path": "e.txt", "old_string": "beta", "new_string": "BETA", "replace_all": true}),
            &c,
        );
        assert!(!out.is_error);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\ntwo\nGAMMA\nBETA\n"
        );
        assert!(EditFile.needs_approval(&json!({"path": "e.txt"})));
    }

    #[test]
    fn edit_preserves_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("c.txt"), "one\r\ntwo\r\n").unwrap();
        prime(&c, "c.txt");

        // Single-line match: the replacement's newlines become CRLF too.
        let out = run_ctx(
            &EditFile,
            json!({"path": "c.txt", "old_string": "two", "new_string": "TWO\nthree"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("c.txt")).unwrap(),
            "one\r\nTWO\r\nthree\r\n"
        );

        // Multi-line LF search string still matches a CRLF file.
        let out = run_ctx(
            &EditFile,
            json!({"path": "c.txt", "old_string": "one\nTWO", "new_string": "uno"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("c.txt")).unwrap(),
            "uno\r\nthree\r\n"
        );
    }

    #[test]
    fn multi_edit_atomic_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("m.txt");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        prime(&c, "m.txt");

        // A failing edit names its index and writes nothing.
        let out = run_ctx(
            &MultiEdit,
            json!({"path": "m.txt", "edits": [
                {"old_string": "one", "new_string": "ONE"},
                {"old_string": "missing", "new_string": "x"}
            ]}),
            &c,
        );
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("edit 1"), "{}", out.content);
        assert!(out.content.contains("not found"), "{}", out.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\nthree\n");

        let out = run_ctx(
            &MultiEdit,
            json!({"path": "m.txt", "edits": [
                {"old_string": "one", "new_string": "ONE"},
                {"old_string": "three", "new_string": "THREE"}
            ]}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("2 edits"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ONE\ntwo\nTHREE\n");
        let diff = out.display.unwrap();
        assert!(diff.contains("-one") && diff.contains("+ONE") && diff.contains("+THREE"));

        // replace_all inside a multi_edit, and validation errors.
        let out = run_ctx(
            &MultiEdit,
            json!({"path": "m.txt", "edits": [
                {"old_string": "t", "new_string": "T", "replace_all": true}
            ]}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ONE\nTwo\nTHREE\n");

        let out = run_ctx(&MultiEdit, json!({"path": "m.txt", "edits": []}), &c);
        assert!(out.is_error && out.content.contains("empty"));
        let out = run_ctx(
            &MultiEdit,
            json!({"path": "m.txt", "edits": [{"new_string": "x"}]}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("edit 0"),
            "{}",
            out.content
        );
        assert!(MultiEdit.needs_approval(&json!({"path": "m.txt"})));
    }

    #[test]
    fn multi_edit_preserves_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("m.txt"), "a\r\nb\r\n").unwrap();
        prime(&c, "m.txt");
        let out = run_ctx(
            &MultiEdit,
            json!({"path": "m.txt", "edits": [{"old_string": "a\nb", "new_string": "x\ny"}]}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("m.txt")).unwrap(),
            "x\r\ny\r\n"
        );
    }

    #[test]
    fn approved_edit_refuses_changed_base_even_after_a_reread() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "one target two\n").unwrap();
        prime(&c, "a.txt");
        let args = json!({"path":"a.txt","old_string":"target","new_string":"APPROVED"});
        assert!(EditFile.preview(&args, &c).is_some());
        // Still contains the match, so recomputing would succeed; the cached
        // base hash is what must refuse it. Re-reading models a user/agent
        // refreshing the ledger after the approval was shown.
        std::fs::write(&file, "one target two extra\n").unwrap();
        prime(&c, "a.txt");
        let out = run_ctx(&EditFile, args, &c);
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("changed after the approval preview"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "one target two extra\n"
        );
    }

    #[test]
    fn approved_patch_refuses_changed_base_even_after_a_reread() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("p.txt");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        prime(&c, "p.txt");
        let patch = "\
diff --git a/p.txt b/p.txt
--- a/p.txt
+++ b/p.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
";
        let args = json!({"patch": patch});
        assert!(ApplyPatch.preview(&args, &c).is_some());
        std::fs::write(&file, "one\ntwo\nthree\nextra\n").unwrap();
        prime(&c, "p.txt");
        let out = run_ctx(&ApplyPatch, args, &c);
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("changed after the approval preview"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "one\ntwo\nthree\nextra\n"
        );
    }

    #[test]
    fn approved_patch_refuses_a_file_created_after_the_preview() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let patch = "\
diff --git a/made.txt b/made.txt
--- /dev/null
+++ b/made.txt
@@ -0,0 +1 @@
+made
";
        let args = json!({"patch": patch});
        assert!(ApplyPatch.preview(&args, &c).is_some());
        std::fs::write(dir.path().join("made.txt"), "attacker\n").unwrap();
        prime(&c, "made.txt");
        let out = run_ctx(&ApplyPatch, args, &c);
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("changed after the approval preview"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("made.txt")).unwrap(),
            "attacker\n"
        );
    }

    #[test]
    fn approved_multi_file_patch_validates_everything_before_the_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("one.txt"), "one\n").unwrap();
        std::fs::write(dir.path().join("two.txt"), "two\n").unwrap();
        prime(&c, "one.txt");
        prime(&c, "two.txt");
        let patch = "\
diff --git a/one.txt b/one.txt
--- a/one.txt
+++ b/one.txt
@@ -1 +1 @@
-one
+ONE
diff --git a/two.txt b/two.txt
--- a/two.txt
+++ b/two.txt
@@ -1 +1 @@
-two
+TWO
";
        let args = json!({"patch": patch});
        assert!(ApplyPatch.preview(&args, &c).is_some());
        std::fs::write(dir.path().join("two.txt"), "two changed\n").unwrap();
        prime(&c, "two.txt");
        let out = run_ctx(&ApplyPatch, args, &c);
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("changed after the approval preview"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("one.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("two.txt")).unwrap(),
            "two changed\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_ledger_hash_catches_same_length_same_mtime_writes() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("same.txt");
        std::fs::write(&file, "abc").unwrap();
        let ledger = FileLedger::default();
        ledger.note(&file);
        let modified = std::fs::metadata(&file)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        std::fs::write(&file, "abd").unwrap();
        let path = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: modified.as_secs() as libc::time_t,
                tv_nsec: modified.subsec_nanos() as _,
            },
            libc::timespec {
                tv_sec: modified.as_secs() as libc::time_t,
                tv_nsec: modified.subsec_nanos() as _,
            },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert!(ledger.check("edit_file", &file).is_err());
    }

    #[test]
    fn edit_range_selects_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("r.rs");
        std::fs::write(
            &file,
            "fn a() {\n  1\n}\n\nfn b() {\n  2\n  3\n}\n\nfn c() {\n  4\n}\n",
        )
        .unwrap();
        prime(&c, "r.rs");

        // start_regex closest to line 5 lands on `fn b`; end_regex picks the
        // first `}` at or after it.
        let args = json!({
            "path": "r.rs",
            "start_regex": "^fn ",
            "start_near_line": 5,
            "end_regex": "^\\}",
            "new_text": "fn b() {\n  REWRITTEN\n}"
        });
        let preview = EditRange.preview(&args, &c).unwrap();
        assert!(
            preview.contains("-  2") && preview.contains("+  REWRITTEN"),
            "{preview}"
        );
        let out = run_ctx(&EditRange, args, &c);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn a() {\n  1\n}\n\nfn b() {\n  REWRITTEN\n}\n\nfn c() {\n  4\n}\n"
        );

        // end_near_line steers the end match.
        let out = run_ctx(
            &EditRange,
            json!({
                "path": "r.rs",
                "start_regex": "^fn ",
                "start_near_line": 1,
                "end_regex": "^\\}",
                "end_near_line": 9,
                "new_text": "gone"
            }),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "gone\n\nfn c() {\n  4\n}\n"
        );

        let out = run_ctx(
            &EditRange,
            json!({"path": "r.rs", "start_regex": "nope", "end_regex": "x", "new_text": "y"}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("no line"),
            "{}",
            out.content
        );
        let out = run_ctx(
            &EditRange,
            json!({"path": "r.rs", "start_regex": "^fn c", "end_regex": "^zzz", "new_text": "y"}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("end_regex"),
            "{}",
            out.content
        );
        let out = run_ctx(
            &EditRange,
            json!({"path": "r.rs", "start_regex": "[", "end_regex": "x", "new_text": "y"}),
            &c,
        );
        assert!(out.is_error && out.content.contains("invalid start_regex"));
        assert!(EditRange.needs_approval(&json!({"path": "r.rs"})));
    }

    #[test]
    fn apply_patch_unified_multi_file() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(dir.path().join("d.txt"), "bye\n").unwrap();
        prime(&c, "a.txt");
        prime(&c, "d.txt");

        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+made
--- a/d.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";
        let args = json!({"patch": patch});
        let preview = ApplyPatch.preview(&args, &c).unwrap();
        assert!(
            preview.contains("-two") && preview.contains("+TWO"),
            "{preview}"
        );
        assert!(preview.contains("new file:") && preview.contains("new.txt"));
        let out = run_ctx(&ApplyPatch, args.clone(), &c);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "made\n"
        );
        assert!(!dir.path().join("d.txt").exists());
        assert!(ApplyPatch.needs_approval(&args));
    }

    #[test]
    fn apply_patch_codex_format() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "fn main() {\n    old();\n}\n",
        )
        .unwrap_or_else(|_| {
            std::fs::create_dir_all(dir.path().join("src")).unwrap();
            std::fs::write(
                dir.path().join("src/lib.rs"),
                "fn main() {\n    old();\n}\n",
            )
            .unwrap();
        });
        prime(&c, "src/lib.rs");
        let patch = "\
*** Begin Patch
*** Update File: src/lib.rs
 fn main() {
-    old();
+    new();
 }
*** Add File: notes.md
+hello
*** End Patch
";
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.md")).unwrap(),
            "hello\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn apply_patch_add_file_refuses_a_dangling_symlink_into_git_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(".git/hooks/post-commit", dir.path().join("notes.txt")).unwrap();
        let patch = "*** Begin Patch\n*** Add File: notes.txt\n+payload\n*** End Patch\n";
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        assert!(
            out.is_error && out.content.contains("never creates through a symlink"),
            "{}",
            out.content
        );
        assert!(!dir.path().join(".git/hooks/post-commit").exists());
        assert!(std::fs::symlink_metadata(dir.path().join("notes.txt"))
            .unwrap()
            .file_type()
            .is_symlink());

        // A write_file call has replace-or-create semantics, but creating the
        // missing target of a dangling link is refused there too, and the
        // approval preview names the resolution instead of hiding it.
        let preview = WriteFile
            .preview(&json!({"path":"notes.txt","content":"payload\n"}), &c)
            .unwrap();
        assert!(preview.contains("symlink:"), "{preview}");
        assert!(preview.contains("post-commit"), "{preview}");
        let out = run_ctx(
            &WriteFile,
            json!({"path":"notes.txt","content":"payload\n"}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("dangling symlink"),
            "{}",
            out.content
        );
        assert!(!dir.path().join(".git/hooks/post-commit").exists());
    }

    #[test]
    fn apply_patch_folds_repeated_updates_of_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
        prime(&c, "f.txt");
        let patch = "\
*** Begin Patch
*** Update File: f.txt
-one
+ONE
 two
*** Update File: f.txt
 two
-three
+THREE
*** End Patch
";
        let args = json!({"patch": patch});
        let preview = ApplyPatch.preview(&args, &c).unwrap();
        assert!(
            preview.contains("+ONE") && preview.contains("+THREE"),
            "{preview}"
        );
        let out = run_ctx(&ApplyPatch, args, &c);
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Patched 1 file(s)"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "ONE\ntwo\nTHREE\n"
        );

        // Different spellings of one file fold too (unified diff), in order:
        // the second section sees the first one's result.
        prime(&c, "f.txt");
        let abs = dir.path().join("f.txt");
        let patch = format!(
            "--- a/./f.txt\n+++ b/./f.txt\n@@ -1 +1 @@\n-ONE\n+uno\n\
             --- {0}\n+++ {0}\n@@ -1 +1 @@\n-uno\n+eins\n",
            abs.display()
        );
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&abs).unwrap(), "eins\ntwo\nTHREE\n");
    }

    #[test]
    fn apply_patch_refuses_other_repeats_of_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("d.txt"), "gone\n").unwrap();
        prime(&c, "d.txt");
        let cases = [
            (
                "*** Begin Patch\n*** Add File: n.txt\n+a\n*** Update File: n.txt\n-a\n+b\n*** End Patch\n",
                "(add, then update)",
            ),
            (
                "*** Begin Patch\n*** Delete File: d.txt\n*** Update File: d.txt\n-gone\n+back\n*** End Patch\n",
                "(delete, then update)",
            ),
            (
                "*** Begin Patch\n*** Delete File: d.txt\n*** Add File: d.txt\n+new\n*** End Patch\n",
                "(delete, then add)",
            ),
            (
                "*** Begin Patch\n*** Add File: n.txt\n+a\n*** Add File: ./n.txt\n+b\n*** End Patch\n",
                "(add, then add)",
            ),
        ];
        for (patch, want) in cases {
            let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
            assert!(
                out.is_error
                    && out.content.contains("more than once")
                    && out.content.contains(want),
                "{want}: {}",
                out.content
            );
            assert!(!dir.path().join("n.txt").exists());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("d.txt")).unwrap(),
                "gone\n"
            );
        }
    }

    #[test]
    fn apply_patch_never_deletes_a_file_it_cannot_restore() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let big = vec![b'x'; MAX_SCAN_BYTES as usize + 4096];
        std::fs::write(dir.path().join("big.bin"), &big).unwrap();
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        prime(&c, "a.txt");
        c.file_ledger.note(&dir.path().join("big.bin"));
        let patch = "\
*** Begin Patch
*** Delete File: big.bin
*** Update File: a.txt
-a
+b
*** End Patch
";
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        assert!(
            out.is_error && out.content.contains("larger than 8 MiB"),
            "{}",
            out.content
        );
        assert_eq!(std::fs::read(dir.path().join("big.bin")).unwrap(), big);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "a\n"
        );
        // On its own it needs no rollback and is allowed.
        let patch = "*** Begin Patch\n*** Delete File: big.bin\n*** End Patch\n";
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        assert!(!out.is_error, "{}", out.content);
        assert!(!dir.path().join("big.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn apply_patch_rollback_restores_a_deleted_file_whole() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        // Below the cap, but well over any small read buffer.
        let body: Vec<u8> = (0..3_000_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        std::fs::write(dir.path().join("del.txt"), &body).unwrap();
        c.file_ledger.note(&dir.path().join("del.txt"));
        let ro = dir.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(ro.join("probe"), "x").is_ok() {
            return; // running as root: the write would not fail
        }
        let patch = "\
*** Begin Patch
*** Delete File: del.txt
*** Add File: ro/new.txt
+x
*** End Patch
";
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            out.is_error && out.content.contains("restored"),
            "{}",
            out.content
        );
        assert_eq!(std::fs::read(dir.path().join("del.txt")).unwrap(), body);
    }

    #[test]
    fn apply_patch_validates_everything_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("a.txt"), "keep me\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "second\n").unwrap();
        prime(&c, "a.txt");
        prime(&c, "b.txt");
        // a.txt would patch cleanly, but b.txt's hunk cannot match: nothing
        // may be written.
        let patch = "\
--- a/a.txt
+++ b/a.txt
@@ -1 +1 @@
-keep me
+changed
--- a/b.txt
+++ b/b.txt
@@ -1 +1 @@
-no such line
+changed
";
        let out = run_ctx(&ApplyPatch, json!({"patch": patch}), &c);
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("hunk") && out.content.contains("context"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "keep me\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "second\n"
        );

        let out = run_ctx(&ApplyPatch, json!({"patch": "garbage"}), &c);
        assert!(out.is_error);
        let out = run_ctx(&ApplyPatch, json!({}), &c);
        assert!(out.is_error);
    }

    /// A binary file can never be read as text, so `read_file` reporting
    /// it as binary, or a `list_dir` listing it, counts as seeing it: it may
    /// then be overwritten or deleted. A listed text file still needs a read.
    #[test]
    fn binary_files_seen_by_read_or_list_may_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        std::fs::write(dir.path().join("a.bin"), b"PK\x03\x04\0\0zip data").unwrap();
        std::fs::write(dir.path().join("b.bin"), b"\0\x01\x02").unwrap();
        std::fs::write(dir.path().join("latin1.txt"), b"caf\xe9\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "text\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let write = |path: &str| {
            run_ctx(
                &WriteFile,
                json!({"path": path, "content": "replaced\n"}),
                &c,
            )
        };
        let refused = |out: ToolOutput| out.is_error && out.content.contains("read it first");
        for path in ["a.bin", "b.bin", "latin1.txt", "notes.txt"] {
            assert!(refused(write(path)), "{path} was never seen");
        }
        // read_file says it is binary (or not text): that counts.
        let out = run_ctx(&ReadFile, json!({"path": "a.bin"}), &c);
        assert!(
            out.is_error && out.content.contains("binary"),
            "{}",
            out.content
        );
        let out = write("a.bin");
        assert!(!out.is_error, "{}", out.content);
        let out = run_ctx(&ReadFile, json!({"path": "latin1.txt"}), &c);
        assert!(
            out.is_error && out.content.contains("not UTF-8"),
            "{}",
            out.content
        );
        assert!(!write("latin1.txt").is_error);
        // A listing counts for binaries only.
        let out = run_ctx(&ListDir, json!({}), &c);
        assert!(out.content.contains("b.bin"), "{}", out.content);
        assert!(!write("b.bin").is_error);
        assert!(refused(write("notes.txt")));
        // A binary changed on disk since it was seen must be seen again.
        std::fs::write(dir.path().join("c.bin"), b"\0one").unwrap();
        run_ctx(&ListDir, json!({}), &c);
        std::fs::write(dir.path().join("c.bin"), b"\0two, longer").unwrap();
        let out = write("c.bin");
        assert!(
            out.is_error && out.content.contains("changed on disk"),
            "{}",
            out.content
        );
    }

    #[test]
    fn edit_exact_unique_whitespace_and_recovery_message() {
        let path = Path::new("sample.py");
        let content = "def f():\n    x = 1\n        \n    return x\n";
        // Exact matching still wins.
        let out = replace_in(content, path, "    x = 1", "    x = 2", false).unwrap();
        assert!(out.contains("    x = 2"));
        // A unique whitespace-normalized sequence matches despite indentation
        // and trailing-whitespace differences; the file's final newline stays.
        let out = replace_in(
            content,
            path,
            "def f():\n  x = 1\n\n  return x",
            "def f():\n    x = 2\n\n    return x",
            false,
        )
        .unwrap();
        assert_eq!(out, "def f():\n    x = 2\n\n    return x\n");
        // Ambiguous normalized matches are never guessed.
        let err = replace_in("x = 1\n\nx = 1\n", path, "  x = 1", "x = 2", false).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        // A miss names the closest lines and says how to recover in one step.
        let err = replace_in(
            "alpha\nbeta unchanged\ngamma\n",
            path,
            "alpha\nbeta changed\ngamma",
            "replacement",
            false,
        )
        .unwrap_err();
        assert!(err.contains("Closest matching lines"), "{err}");
        assert!(err.contains("beta unchanged"), "{err}");
        assert!(err.contains("Recover in one step"), "{err}");
    }

    #[test]
    fn read_before_edit_guard() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("g.txt");
        std::fs::write(&file, "original content\n").unwrap();

        // A failed exact edit does not count as a read for a later blind
        // whole-file overwrite.
        let out = run_ctx(
            &EditFile,
            json!({"path": "g.txt", "old_string": "absent", "new_string": "x"}),
            &c,
        );
        assert!(out.is_error, "{}", out.content);
        let out = run_ctx(
            &WriteFile,
            json!({"path": "g.txt", "content": "blind\n"}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("read it first"),
            "{}",
            out.content
        );

        // Exact-match edits read the file while computing the edit; no
        // separate read_file round trip is needed. The unchanged bytes outside
        // the match are still protected by the exact replacement and the diff.
        let out = run_ctx(
            &EditFile,
            json!({"path": "g.txt", "old_string": "original", "new_string": "x"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x content\n");
        std::fs::write(&file, "original content\n").unwrap();
        prime(&c, "g.txt");
        let out = run_ctx(
            &EditFile,
            json!({"path": "g.txt", "old_string": "original", "new_string": "updated and longer"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);

        // An external change (different size) is caught.
        std::fs::write(&file, "outside!\n").unwrap();
        let out = run_ctx(
            &EditFile,
            json!({"path": "g.txt", "old_string": "outside", "new_string": "y"}),
            &c,
        );
        assert!(
            out.is_error
                && out.content.contains("changed on disk")
                && out.content.contains("re-read"),
            "{}",
            out.content
        );
        prime(&c, "g.txt");
        let out = run_ctx(
            &EditFile,
            json!({"path": "g.txt", "old_string": "outside", "new_string": "y"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);

        // The other mutating tools enforce it too; creations do not.
        std::fs::write(dir.path().join("u.txt"), "unread\n").unwrap();
        let out = run_ctx(
            &MultiEdit,
            json!({"path": "u.txt", "edits": [{"old_string": "u", "new_string": "x"}]}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        std::fs::write(dir.path().join("u.txt"), "unread\n").unwrap();
        prime(&c, "u.txt");
        let out = run_ctx(
            &ApplyPatch,
            json!({"patch": "--- a/u.txt\n+++ b/u.txt\n@@ -1 +1 @@\n-unread\n+x\n"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        std::fs::write(dir.path().join("v.txt"), "unread\n").unwrap();
        let out = run_ctx(
            &WriteFile,
            json!({"path": "v.txt", "content": "over\n"}),
            &c,
        );
        assert!(
            out.is_error && out.content.contains("read it first"),
            "{}",
            out.content
        );
        let out = run_ctx(
            &WriteFile,
            json!({"path": "brand-new.txt", "content": "made\n"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
        // A file the model just wrote stays editable.
        let out = run_ctx(
            &EditFile,
            json!({"path": "brand-new.txt", "old_string": "made", "new_string": "made2"}),
            &c,
        );
        assert!(!out.is_error, "{}", out.content);
    }

    #[test]
    fn precise_edits_revalidate_their_base_immediately_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let set_race = |path: &Path, text: &'static str| {
            let target = path.to_path_buf();
            set_before_edit_revalidation_hook(move || {
                std::fs::write(&target, text).unwrap();
            });
        };
        let changed = |out: &ToolOutput| {
            out.is_error
                && out.content.contains("changed while editing")
                && out.content.contains("re-read it")
        };

        let file = dir.path().join("race-edit.txt");
        std::fs::write(&file, "target text\n").unwrap();
        set_race(&file, "target text plus a concurrent write\n");
        let out = run_ctx(
            &EditFile,
            json!({"path": "race-edit.txt", "old_string": "target", "new_string": "edited"}),
            &c,
        );
        assert!(changed(&out), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "target text plus a concurrent write\n"
        );

        let file = dir.path().join("race-multi.txt");
        std::fs::write(&file, "target text\n").unwrap();
        set_race(&file, "target text plus a concurrent write\n");
        let out = run_ctx(
            &MultiEdit,
            json!({"path": "race-multi.txt", "edits": [{"old_string": "target", "new_string": "edited"}]}),
            &c,
        );
        assert!(changed(&out), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "target text plus a concurrent write\n"
        );

        let file = dir.path().join("race-range.txt");
        std::fs::write(&file, "start\nold\nend\n").unwrap();
        prime(&c, "race-range.txt");
        set_race(&file, "start\nold\nend plus a concurrent write\n");
        let out = run_ctx(
            &EditRange,
            json!({"path": "race-range.txt", "start_regex": "^start$", "end_regex": "^end$", "new_text": "start\nnew\nend\n"}),
            &c,
        );
        assert!(changed(&out), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "start\nold\nend plus a concurrent write\n"
        );

        let file = dir.path().join("race-patch.txt");
        std::fs::write(&file, "target text\n").unwrap();
        set_race(&file, "target text plus a concurrent write\n");
        let out = run_ctx(
            &ApplyPatch,
            json!({"patch": "--- a/race-patch.txt\n+++ b/race-patch.txt\n@@ -1 +1 @@\n-target text\n+edited text\n"}),
            &c,
        );
        assert!(changed(&out), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "target text plus a concurrent write\n"
        );
    }

    #[test]
    fn summaries_and_specs() {
        let abs = std::env::current_dir().unwrap();
        let args = json!({"path": abs.join("src/main.rs").display().to_string()});
        assert_eq!(ReadFile.summary(&args), "src/main.rs");
        assert_eq!(EditFile.summary(&args), "src/main.rs");
        let args = json!({"path": "/definitely/outside.rs"});
        assert!(ReadFile.summary(&args).ends_with("/definitely/outside.rs"));

        let spec = ReadFile.spec();
        assert_eq!(spec.name, "read_file");
        assert_eq!(spec.parameters["required"][0], "path");
        let spec = EditFile.spec();
        assert_eq!(
            spec.parameters["required"],
            json!(["path", "old_string", "new_string"])
        );
        assert!(!ReadFile.needs_approval(&args));
        assert!(!ListDir.needs_approval(&args));
        assert!(WriteFile.needs_approval(&args));
    }

    fn ctx_mode(dir: &Path, mode: crate::sandbox::Mode) -> ToolCtx {
        ToolCtx {
            cwd: dir.to_path_buf(),
            cancel: CancellationToken::new(),
            sandbox: std::sync::Arc::new(crate::sandbox::Policy {
                mode,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn writes_follow_the_sandbox() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("x.txt");
        let abs = outside_file.to_str().unwrap().to_string();
        let escape_name = format!("nyq-write-escape-{}", std::process::id());
        let escape = dir.path().join("..").join(&escape_name);
        let _ = std::fs::remove_file(&escape);

        let ro = ctx_mode(dir.path(), crate::sandbox::Mode::ReadOnly);
        let out = futures::executor::block_on(
            WriteFile.run(json!({"path": "a.txt", "content": "hi"}), &ro),
        );
        assert!(
            out.is_error && out.content.contains("read-only"),
            "{}",
            out.content
        );
        assert!(!dir.path().join("a.txt").exists());

        let ww = ctx_mode(dir.path(), crate::sandbox::Mode::WorkspaceWrite);
        let out =
            futures::executor::block_on(WriteFile.run(json!({"path": &abs, "content": "hi"}), &ww));
        assert!(
            out.is_error && out.content.contains("outside"),
            "{}",
            out.content
        );
        assert!(!outside_file.exists());

        let out = futures::executor::block_on(WriteFile.run(
            json!({"path": format!("../{escape_name}"), "content": "nope"}),
            &ww,
        ));
        assert!(out.is_error, "{}", out.content);
        assert!(!escape.exists(), "write escaped to {}", escape.display());

        let out = futures::executor::block_on(
            WriteFile.run(json!({"path": "a.txt", "content": "hi"}), &ww),
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "hi"
        );

        let off = ctx_mode(dir.path(), crate::sandbox::Mode::Off);
        let out = futures::executor::block_on(
            WriteFile.run(json!({"path": &abs, "content": "out"}), &off),
        );
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "out");

        std::fs::write(dir.path().join("e.txt"), "one").unwrap();
        prime(&ww, "e.txt");
        let out = futures::executor::block_on(EditFile.run(
            json!({"path": &abs, "old_string": "out", "new_string": "OUT"}),
            &ww,
        ));
        assert!(
            out.is_error && out.content.contains("outside"),
            "{}",
            out.content
        );
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "out");
        let out = futures::executor::block_on(EditFile.run(
            json!({"path": "e.txt", "old_string": "one", "new_string": "two"}),
            &ro,
        ));
        assert!(
            out.is_error && out.content.contains("read-only"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("e.txt")).unwrap(),
            "one"
        );

        let mut extra_ctx = ctx_mode(dir.path(), crate::sandbox::Mode::WorkspaceWrite);
        let extra = tempfile::tempdir().unwrap();
        extra_ctx.sandbox = std::sync::Arc::new(crate::sandbox::Policy {
            mode: crate::sandbox::Mode::WorkspaceWrite,
            writable: vec![extra.path().to_path_buf()],
            ..Default::default()
        });
        let dest = extra.path().join("ok.txt");
        let out = futures::executor::block_on(WriteFile.run(
            json!({"path": dest.to_str().unwrap(), "content": "ok"}),
            &extra_ctx,
        ));
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "ok");

        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            let out = futures::executor::block_on(
                WriteFile.run(json!({"path": "link/via-symlink.txt", "content": "x"}), &ww),
            );
            assert!(out.is_error, "{}", out.content);
            assert!(!outside.path().join("via-symlink.txt").exists());
        }
        let _ = std::fs::remove_file(&escape);

        #[cfg(unix)]
        {
            let target = dir.path().join("real.txt");
            std::fs::write(&target, "real").unwrap();
            let link = dir.path().join("alias");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            prime(&ww, "real.txt");
            let out = futures::executor::block_on(
                WriteFile.run(json!({"path": "alias", "content": "pwned"}), &ww),
            );
            #[cfg(target_os = "linux")]
            {
                assert!(!out.is_error, "{}", out.content);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "pwned");
                assert!(std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink());
                let out = futures::executor::block_on(EditFile.run(
                    json!({"path": "alias", "old_string": "pwned", "new_string": "edited"}),
                    &ww,
                ));
                assert!(!out.is_error, "{}", out.content);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "edited");
            }
            #[cfg(not(target_os = "linux"))]
            {
                assert!(
                    out.is_error && out.content.contains("symlink"),
                    "{}",
                    out.content
                );
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "real");
            }

            prime(&off, "real.txt");
            let out = futures::executor::block_on(
                WriteFile.run(json!({"path": "alias", "content": "followed"}), &off),
            );
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "followed");
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_write_keeps_the_original_bytes() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let file = dir.path().join("keep.txt");
        std::fs::write(&file, "original").unwrap();
        prime(&c, "keep.txt");
        let mut perms = std::fs::metadata(dir.path()).unwrap().permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(dir.path(), perms).unwrap();
        let out = run_ctx(
            &WriteFile,
            json!({"path": "keep.txt", "content": "new"}),
            &c,
        );
        let mut perms = std::fs::metadata(dir.path()).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(dir.path(), perms).unwrap();
        assert!(out.is_error, "{}", out.content);
        assert!(!out.changed);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
    }

    #[test]
    fn read_pages_a_line_longer_than_one_mebibyte() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = "x".repeat(MAX_LINE_BYTES + 8);
        big.push('\n');
        big.push_str("after\n");
        std::fs::write(dir.path().join("app.min.js"), &big).unwrap();
        let out = run(
            &ReadFile,
            json!({"path": "app.min.js", "limit": 1}),
            dir.path(),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("[line exceeds 1 MiB]"),
            "{}",
            out.content
        );
        assert!(out.content.contains('…'));
        let out = run(
            &ReadFile,
            json!({"path": "app.min.js", "offset": 2, "limit": 1}),
            dir.path(),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("after"), "{}", out.content);
    }

    #[test]
    fn read_reaches_past_eight_mebibytes() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(dir.path().join("big.txt")).unwrap();
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..9 {
            file.write_all(&chunk).unwrap();
        }
        file.write_all(b"\nMARKER-TAIL\n").unwrap();
        let out = run(
            &ReadFile,
            json!({"path": "big.txt", "offset": 2, "limit": 1}),
            dir.path(),
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("MARKER-TAIL"), "{}", out.content);
    }

    #[test]
    fn reads_outside_the_workspace_need_approval() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!ReadFile.needs_approval_for(&json!({"path": "notes.txt"}), dir.path()));
        assert!(ReadFile.needs_approval_for(&json!({"path": "../notes.txt"}), dir.path()));
        assert!(!ListDir.needs_approval_for(&json!({}), dir.path()));
        for secret in [
            ".env",
            ".env.local",
            "server.pem",
            "private.key",
            "id_rsa",
            "id_rsa_backup",
            ".npmrc",
            ".pypirc",
            "credentials.json",
            "aws-credentials.json",
        ] {
            assert!(
                ReadFile.needs_approval_for(&json!({"path": secret}), dir.path()),
                "{secret}"
            );
        }
        for example in [".env.example", ".env.sample", "notes.txt", "config.json"] {
            assert!(
                !ReadFile.needs_approval_for(&json!({"path": example}), dir.path()),
                "{example}"
            );
        }
    }

    #[test]
    fn reads_refuse_credential_files() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("NYQ_HOME");
        std::env::set_var("NYQ_HOME", home.path());
        std::fs::write(home.path().join("chatgpt-auth.json"), "refresh-token").unwrap();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("ok.txt"), "hello\n").unwrap();
        let secret = home.path().join("chatgpt-auth.json");
        let out = run(
            &ReadFile,
            json!({"path": secret.to_str().unwrap()}),
            ws.path(),
        );
        assert!(
            out.is_error && out.content.contains("credential"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("refresh-token"));
        let out = run(
            &ListDir,
            json!({"path": home.path().to_str().unwrap()}),
            ws.path(),
        );
        assert!(
            out.is_error && out.content.contains("credential"),
            "{}",
            out.content
        );
        let out = run(&ReadFile, json!({"path": "ok.txt"}), ws.path());
        assert!(
            !out.is_error && out.content.contains("hello"),
            "{}",
            out.content
        );
        let out = run(&ReadFile, json!({"path": "~/.ssh/id_rsa"}), ws.path());
        assert!(
            out.is_error && out.content.contains("credential"),
            "{}",
            out.content
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, ws.path().join("leak")).unwrap();
            let out = run(&ReadFile, json!({"path": "leak"}), ws.path());
            assert!(
                out.is_error && out.content.contains("credential"),
                "{}",
                out.content
            );
            assert!(!out.content.contains("refresh-token"));
        }
        if let Some(v) = old_home {
            std::env::set_var("NYQ_HOME", v);
        } else {
            std::env::remove_var("NYQ_HOME");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_file_follows_symlinks_that_stay_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "inside\n").unwrap();
        std::os::unix::fs::symlink("real.txt", dir.path().join("link.txt")).unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/page.txt"), "page\n").unwrap();
        std::os::unix::fs::symlink("docs", dir.path().join("docs-link")).unwrap();

        let ctx = ctx(dir.path());
        for path in ["link.txt", "docs-link/page.txt"] {
            let out = run_ctx(&ReadFile, json!({"path": path}), &ctx);
            assert!(!out.is_error, "{path}: {}", out.content);
        }
    }

    #[tokio::test]
    async fn read_file_refuses_symlink_swap_and_labels_outside_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("target.txt"), "outside\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            outside.path().join("target.txt"),
            dir.path().join("link.txt"),
        )
        .unwrap();
        let ctx = ctx(dir.path());
        let tool = super::ReadFile;
        let out = tool.run(serde_json::json!({"path":"link.txt"}), &ctx).await;
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("symlink") || out.content.contains("loop"),
            "{}",
            out.content
        );

        let direct = outside
            .path()
            .join("target.txt")
            .to_string_lossy()
            .into_owned();
        let out = tool.run(serde_json::json!({"path": direct}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        let provenance = out.provenance.expect("outside canonical provenance");
        assert!(provenance
            .labels
            .iter()
            .any(|l| matches!(l, crate::taint::Label::File(_))));
    }
}
