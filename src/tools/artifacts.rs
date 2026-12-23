//! Large tool results: output over [`SPILL_AT`] bytes is stored in full under
//! `<home>/artifacts/<session>/<id>.txt` and the model gets its head and tail
//! plus the id; `read_tool_result` pages through (or searches) the stored text.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{redact, redact::StreamScrub, Registry, Tool, ToolCtx, ToolOutput};
use crate::types::ToolSpec;

/// Results larger than this are stored as artifacts (not `skill` results,
/// which `skill_chunk_bytes` already splits into parts).
pub(crate) const SPILL_AT: usize = 16 * 1024;
const HEAD: usize = 3 * 1024;
const TAIL: usize = 1024;
const READ_DEFAULT: usize = 8 * 1024;
const READ_MAX: usize = 64 * 1024;
const QUERY_MAX_MATCHES: usize = 50;
pub(crate) const TOOL: &str = "read_tool_result";

/// Artifact directory name for a session; without one (subagents, tests),
/// a per-process name.
pub(crate) fn session_key(session: Option<&str>) -> String {
    match session.map(safe).filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => format!("process-{}", std::process::id()),
    }
}

fn safe(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect()
}

fn dir(home: &Path, key: &str) -> PathBuf {
    home.join("artifacts").join(key)
}

/// Delete one session's spilled tool results. A missing directory is fine.
pub(crate) fn remove_session(home: &Path, session_id: &str) {
    let key = safe(session_id);
    if key.is_empty() {
        return;
    }
    let _ = std::fs::remove_dir_all(dir(home, &key));
}

/// Copy one session's stored results to another (`/fork`), so the ids in the
/// copied transcript still work.
pub(crate) fn copy_session(home: &Path, from: &str, to: &str) -> std::io::Result<()> {
    let (from, to) = (dir(home, &safe(from)), dir(home, &safe(to)));
    copy_files(&from, &to)?;
    copy_files(&from.join("images"), &to.join("images"))
}

/// Copy the files directly in `from`, if it exists.
fn copy_files(from: &Path, to: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(from) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(to)?;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn floor(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// The size over which a result is stored: `max_tool_result_bytes`, or
/// [`SPILL_AT`]. A project may set it too, so it has bounds.
fn spill_at() -> usize {
    crate::settings::current()
        .max_tool_result_bytes
        .map_or(SPILL_AT, |n| n.clamp(1024, 1024 * 1024) as usize)
}

/// Store `content` when it is too large and return what the model should see.
pub(crate) fn spill(home: &Path, key: &str, call_id: &str, tool: &str, content: String) -> String {
    spill_over(spill_at(), home, key, call_id, tool, content)
}

fn spill_over(
    limit: usize,
    home: &Path,
    key: &str,
    call_id: &str,
    tool: &str,
    content: String,
) -> String {
    let content = match redact::scrub(&content) {
        std::borrow::Cow::Borrowed(_) => content,
        std::borrow::Cow::Owned(clean) => clean,
    };
    if content.len() <= limit || tool == TOOL || tool == "skill" {
        return content;
    }
    let head = floor(&content, HEAD.min(limit / 2));
    let tail = ceil(&content, content.len() - TAIL.min(limit / 4)).max(head);
    let total = content.len();
    let note = match store_result(home, key, call_id, tool, &content) {
        Ok(id) => format!(
            "[Full output: {total} bytes, stored as tool result \"{id}\". Call {TOOL} with {{\"id\": \"{id}\", \"offset\": {head}}} \
             to page through it (limit up to {READ_MAX} bytes), or with \"query\" to find matching lines.]"
        ),
        Err(e) => format!("[Output was {total} bytes; the middle was dropped (could not store it: {e}).]"),
    };
    format!(
        "{}\n… [{} bytes omitted] …\n{}\n{note}",
        &content[..head],
        tail - head,
        &content[tail..]
    )
}

/// Store a tool result in full, whatever its size, and return its id for
/// `read_tool_result`. The id depends only on the call and the content, so
/// storing the same result again reuses it.
pub(crate) fn store_result(
    home: &Path,
    key: &str,
    call_id: &str,
    tool: &str,
    content: &str,
) -> std::io::Result<String> {
    let content = redact::scrub(content);
    let mut hash = Sha256::new();
    hash.update(call_id.as_bytes());
    hash.update([0]);
    hash.update(content.as_bytes());
    let digest: String = hash
        .finalize()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    let id = format!(
        "{}-{digest}",
        safe(tool).chars().take(40).collect::<String>()
    );
    crate::session::write_private(
        &dir(home, key).join(format!("{id}.txt")),
        content.as_bytes(),
    )?;
    Ok(id)
}

/// Keep a downloaded file (a PDF or image from `web_fetch`) with the session's
/// artifacts, named by its content. Returns where it was saved.
pub(crate) fn store_file(
    home: &Path,
    key: &str,
    ext: &str,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    let digest: String = Sha256::digest(bytes)
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = dir(home, key).join(format!("fetch-{digest}.{}", safe(ext)));
    crate::session::write_private(&path, bytes)?;
    Ok(path)
}

/// A streaming artifact writer. Every chunk passes through incremental secret
/// redaction before it touches disk, so a credential split across pipe reads is
/// still withheld.
pub(crate) struct OpenResult {
    id: String,
    file: std::fs::File,
    scrub: StreamScrub,
}

impl OpenResult {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let clean = self.scrub.push(bytes);
        self.file.write_all(&clean)
    }

    pub(crate) fn finish(&mut self) -> std::io::Result<()> {
        let clean = self.scrub.finish();
        self.file.write_all(&clean)
    }
}

use std::io::Write as _;

/// Start a stored result for output that is still arriving.
pub(crate) fn store_open(home: &Path, key: &str, tool: &str) -> std::io::Result<OpenResult> {
    let id = format!(
        "{}-{}",
        safe(tool),
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    let path = dir(home, key).join(format!("{id}.txt"));
    crate::session::write_private(&path, b"")?;
    let file = crate::tools::safeio::open_append_private(&path, false)?;
    Ok(OpenResult {
        id,
        file,
        scrub: StreamScrub::default(),
    })
}

/// First line of a record: the sources of its text, as JSON.
const RECORD: &str = "[nyq record ";

/// `T12` as its kind and number: a turn (M), tool call (T) or replaced
/// summary (L) saved by a compaction.
fn record_id(id: &str) -> Option<(char, usize)> {
    let digits = id.strip_prefix(['M', 'T', 'L'])?;
    let plain = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    Some((id.chars().next()?, digits.parse().ok().filter(|_| plain)?))
}

/// The numbers of the records of one kind, lowest first.
fn record_numbers(home: &Path, key: &str, kind: char) -> Vec<usize> {
    let mut numbers: Vec<usize> = std::fs::read_dir(dir(home, key))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let (k, number) = record_id(name.to_str()?.strip_suffix(".txt")?)?;
            (k == kind).then_some(number)
        })
        .collect();
    numbers.sort_unstable();
    numbers
}

pub(crate) fn highest_record(home: &Path, key: &str, kind: char) -> usize {
    record_numbers(home, key, kind).pop().unwrap_or(0)
}

/// Save a record a compaction refers to, with where its text came from.
pub(crate) fn store_record(
    home: &Path,
    key: &str,
    id: &str,
    labels: &std::collections::BTreeSet<&crate::taint::Label>,
    text: &str,
) -> std::io::Result<()> {
    let text = format!("{RECORD}{}]\n{text}", json!(labels));
    crate::session::write_private(
        &dir(home, key).join(format!("{id}.txt")),
        redact::scrub(&text).as_bytes(),
    )
}

/// The sources a record names in its first line.
fn record_labels(home: &Path, key: &str, id: &str) -> crate::taint::Labels {
    let id = id.trim().trim_end_matches(".txt");
    let ids: Vec<String> = match (record_id(id), id) {
        (Some(_), _) => vec![id.to_string()],
        (None, "M" | "T" | "L") => {
            let kind = id.chars().next().unwrap_or('T');
            let numbers = record_numbers(home, key, kind);
            numbers.iter().map(|n| format!("{id}{n}")).collect()
        }
        _ => Vec::new(),
    };
    let mut labels: crate::taint::Labels = ids
        .iter()
        .filter_map(|id| std::fs::read_to_string(dir(home, key).join(format!("{id}.txt"))).ok())
        .filter_map(|text| {
            let raw = text
                .lines()
                .next()?
                .strip_prefix(RECORD)?
                .strip_suffix(']')?;
            serde_json::from_str::<Vec<String>>(raw).ok()
        })
        .flatten()
        .filter_map(|raw| crate::taint::Label::parse(&raw))
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

/// The lines containing `query` in every record of one kind, newest first.
fn search_records(home: &Path, key: &str, kind: &str, query: &str) -> String {
    let mut out = format!("[records {kind}: lines containing {query:?}, newest first]\n");
    let mut n = 0;
    let numbers = record_numbers(home, key, kind.chars().next().unwrap_or('T'));
    'all: for number in numbers.into_iter().rev() {
        let Ok(text) = std::fs::read_to_string(dir(home, key).join(format!("{kind}{number}.txt")))
        else {
            continue;
        };
        for (i, line) in redact::scrub(&text).lines().enumerate().skip(1) {
            if !line.contains(query) {
                continue;
            }
            if n == QUERY_MAX_MATCHES || out.len() + line.len() > READ_MAX {
                out.push_str("[more matches not shown; refine the query or open one record]\n");
                break 'all;
            }
            out.push_str(&format!("{kind}{number}:{}|{line}\n", i + 1));
            n += 1;
        }
    }
    if n == 0 {
        out.push_str("(no matches)\n");
    }
    out.trim_end().to_string()
}

/// A byte range of a stored result, or the lines containing `query`.
pub(crate) fn read(
    home: &Path,
    key: &str,
    id: &str,
    offset: usize,
    limit: usize,
    query: Option<&str>,
) -> Result<String, String> {
    let id = id.trim().trim_end_matches(".txt");
    if id.is_empty() || safe(id) != id {
        return Err(format!("invalid tool result id \"{id}\""));
    }
    if let ("M" | "T" | "L", Some(query)) = (id, query.map(str::trim).filter(|q| !q.is_empty())) {
        return Ok(search_records(home, key, id, query));
    }
    let path = dir(home, key).join(format!("{id}.txt"));
    let text = std::fs::read_to_string(&path).map_err(|_| {
        format!("no stored tool result \"{id}\" in this session; copy the id exactly from the truncated tool output")
    })
        .map(|text| redact::scrub(&text).into_owned())?;
    if let Some(query) = query.map(str::trim).filter(|q| !q.is_empty()) {
        let mut out = format!("[tool result {id}: lines containing {query:?}]\n");
        let mut n = 0;
        for (i, line) in text.lines().enumerate().filter(|(_, l)| l.contains(query)) {
            if n == QUERY_MAX_MATCHES || out.len() + line.len() > READ_MAX {
                out.push_str("[more matches not shown; refine the query or page with offset]\n");
                break;
            }
            out.push_str(&format!("{}|{line}\n", i + 1));
            n += 1;
        }
        if n == 0 {
            out.push_str("(no matches)\n");
        }
        return Ok(out.trim_end().to_string());
    }
    let start = ceil(&text, offset);
    let end = floor(&text, start.saturating_add(limit.clamp(1, READ_MAX))).max(start);
    let mut out = format!(
        "[tool result {id}: bytes {start}-{end} of {}]\n{}",
        text.len(),
        &text[start..end]
    );
    if end < text.len() {
        out.push_str(&format!(
            "\n[{} more bytes; continue with offset {end}]",
            text.len() - end
        ));
    }
    Ok(out)
}

struct ReadToolResult;

#[async_trait::async_trait]
impl Tool for ReadToolResult {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL.into(),
            description: "Page through (offset/limit, bytes) or search (query) a large tool result stored in this \
                session, by the id its truncated output gives. After a compaction also what the summary replaced: \
                turns (M1), tool calls (T1) and earlier summaries (L1); id \"T\" with a query searches every call."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "offset": {"type": "integer"},
                    "limit": {"type": "integer", "description": "Default 8192, max 65536."},
                    "query": {"type": "string", "description": "Return the lines containing this text."}
                },
                "required": ["id"]
            }),
        }
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        // Reads stored results under ~/.nyq — outside the workspace conflict
        // graph, so plain reads.
        super::Effects::reads_only()
    }

    fn summary(&self, args: &Value) -> String {
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        match (
            args.get("query").and_then(Value::as_str),
            args.get("offset").and_then(Value::as_u64),
        ) {
            (Some(q), _) => format!("{id} \"{q}\""),
            (None, Some(o)) => format!("{id} @{o}"),
            _ => id.to_string(),
        }
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(id) = args.get("id").and_then(Value::as_str) else {
            return ToolOutput::err("read_tool_result: missing required argument `id`.");
        };
        let num = |k: &str| args.get(k).and_then(Value::as_u64).map(|n| n as usize);
        let key = session_key(ctx.session_id.as_deref());
        let query = args.get("query").and_then(Value::as_str);
        match read(
            &crate::config::home(),
            &key,
            id,
            num("offset").unwrap_or(0),
            num("limit").unwrap_or(READ_DEFAULT),
            query,
        ) {
            Ok(s) => {
                let labels = record_labels(&crate::config::home(), &key, id);
                let provenance = crate::taint::Provenance {
                    labels,
                    ..Default::default()
                };
                ToolOutput {
                    provenance: (!provenance.labels.is_empty()).then(|| Box::new(provenance)),
                    ..ToolOutput::ok(s)
                }
            }
            Err(e) => ToolOutput::err(e),
        }
    }
}

pub fn register(r: &mut Registry) {
    r.add(Box::new(ReadToolResult));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_smaller_limit_shortens_the_excerpt_too() {
        let home = tempfile::tempdir().unwrap();
        let spill = |limit| {
            let content = "x".repeat(5000);
            spill_over(limit, home.path(), "s", "c", "bash", content)
        };
        assert_eq!(spill(5000).len(), 5000);
        let short = spill(1024);
        assert!(
            short.contains("bytes omitted") && short.len() < 1400,
            "{short}"
        );
    }

    #[test]
    fn a_fork_can_read_the_original_results() {
        let home = tempfile::tempdir().unwrap();
        copy_session(home.path(), "none", "new").unwrap();
        let folder = dir(home.path(), "old");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("r1.txt"), "stored").unwrap();
        std::fs::create_dir_all(folder.join("images")).unwrap();
        std::fs::write(folder.join("images/a.png"), "image").unwrap();
        copy_session(home.path(), "old", "new").unwrap();
        remove_session(home.path(), "old");
        assert!(dir(home.path(), "new").join("images/a.png").is_file());
        let copied = dir(home.path(), "new").join("r1.txt");
        assert_eq!(std::fs::read_to_string(copied).unwrap(), "stored");
    }

    #[test]
    fn records_are_numbered_searched_and_keep_their_sources() {
        use crate::taint::Label;
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let web = Label::Web("evil.example".into());
        store_record(h, "s", "T9", &Default::default(), "clean needle").unwrap();
        store_record(h, "s", "T10", &[&web].into(), "a\nneedle from the web").unwrap();
        store_record(h, "s", "M2", &Default::default(), "a turn").unwrap();
        std::fs::write(dir(h, "s").join("T99x.txt"), "a result").unwrap();
        assert_eq!(highest_record(h, "s", 'T'), 10);
        assert_eq!(highest_record(h, "s", 'L'), 0);

        let found = read(h, "s", "T", 0, 1000, Some("needle")).unwrap();
        let newest = found.find("T10:3|needle from the web").unwrap();
        assert!(newest < found.find("T9:2|clean needle").unwrap(), "{found}");
        assert!(!found.contains("nyq record"));
        assert!(read(h, "s", "T10", 0, 1000, None)
            .unwrap()
            .contains("needle from the web"));

        assert_eq!(record_labels(h, "s", "T10"), std::slice::from_ref(&web));
        assert_eq!(record_labels(h, "s", "T"), [web]);
        assert!(record_labels(h, "s", "T9").is_empty());
        assert!(record_labels(h, "s", "T99x").is_empty());
    }

    #[test]
    fn large_results_are_stored_and_paged() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        assert_eq!(spill(h, "s1", "call", "bash", "small".into()), "small");

        let full: String = (0..2000).map(|i| format!("line {i:04} é\n")).collect();
        assert!(full.len() > SPILL_AT);
        let shown = spill(h, "s1", "call_1", "mcp__srv__big", full.clone());
        assert!(shown.len() < HEAD + TAIL + 600, "{}", shown.len());
        assert!(shown.starts_with("line 0000"));
        assert!(shown.contains("line 1999"));
        assert!(shown.contains("bytes omitted"));
        let id = shown
            .split("stored as tool result \"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        assert!(id.starts_with("mcp__srv__big-"));
        let file = h.join("artifacts/s1").join(format!("{id}.txt"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), full);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Page through the whole thing and get it back exactly.
        let mut offset = 0;
        let mut rebuilt = String::new();
        loop {
            let page = read(h, "s1", &id, offset, 5000, None).unwrap();
            let (header, rest) = page.split_once('\n').unwrap();
            let range = header
                .split("bytes ")
                .nth(1)
                .unwrap()
                .split(' ')
                .next()
                .unwrap();
            let (a, b) = range.split_once('-').unwrap();
            let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
            assert_eq!(a, offset);
            rebuilt.push_str(&rest[..b - a]);
            if b == full.len() {
                assert!(!page.contains("more bytes"));
                break;
            }
            assert!(page.contains(&format!("continue with offset {b}")));
            offset = b;
        }
        assert_eq!(rebuilt, full);

        // An offset inside a multi-byte character snaps forward.
        let mid = full.find('é').unwrap() + 1;
        assert!(read(h, "s1", &id, mid, 10, None)
            .unwrap()
            .contains(&format!("bytes {}-", mid + 1)));
        let found = read(h, "s1", &id, 0, 0, Some("line 1234")).unwrap();
        assert!(found.contains("1235|line 1234 é"), "{found}");
        assert!(read(h, "s1", &id, 0, 0, Some("nope"))
            .unwrap()
            .contains("(no matches)"));

        assert!(read(h, "s1", "../../etc/passwd", 0, 10, None)
            .unwrap_err()
            .contains("invalid"));
        assert!(read(h, "other-session", &id, 0, 10, None)
            .unwrap_err()
            .contains("no stored tool result"));
        // The reader's own output is never stored again.
        assert_eq!(spill(h, "s1", "c", TOOL, full.clone()), full);
        assert_eq!(
            spill(h, "s1", "c", "skill", full.clone()),
            full,
            "skills are chunked by skill_chunk_bytes"
        );

        let _ = spill(h, "s2", "other", "bash", full);
        remove_session(h, "s1");
        assert!(!h.join("artifacts/s1").exists());
        assert!(h.join("artifacts/s2").exists());
        remove_session(h, "../../etc");
        assert!(h.join("artifacts/s2").exists());
        assert!(h.exists());
    }

    #[test]
    fn stored_results_are_redacted_and_queries_have_no_secret_oracle() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let content = format!("line one\naws_secret_access_key = {secret}\nline three");
        let id = store_result(h, "s1", "call", "bash", &content).unwrap();
        let file = h.join("artifacts/s1").join(format!("{id}.txt"));
        let disk = std::fs::read_to_string(file).unwrap();
        assert!(!disk.contains(secret), "{disk}");
        assert!(
            disk.contains("aws_secret_access_key = [redacted]"),
            "{disk}"
        );

        let exact = read(h, "s1", &id, 0, READ_MAX, Some(secret)).unwrap();
        let wrong = read(h, "s1", &id, 0, READ_MAX, Some("wrong-guess")).unwrap();
        assert!(exact.contains("(no matches)"), "{exact}");
        assert_eq!(
            exact.split_once('\n').map(|(_, body)| body),
            wrong.split_once('\n').map(|(_, body)| body)
        );
        assert!(read(h, "s1", &id, 0, READ_MAX, Some("[redacted]"))
            .unwrap()
            .contains("aws_secret_access_key = [redacted]"));
    }

    #[test]
    fn legacy_unredacted_artifacts_are_scrubbed_before_reading() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        crate::session::write_private(
            &h.join("artifacts/s1/legacy.txt"),
            format!("aws_secret_access_key = {secret}\n").as_bytes(),
        )
        .unwrap();
        let exact = read(h, "s1", "legacy", 0, READ_MAX, Some(secret)).unwrap();
        assert!(exact.contains("(no matches)"), "{exact}");
        assert!(read(h, "s1", "legacy", 0, READ_MAX, None)
            .unwrap()
            .contains("[redacted]"));
    }
}
