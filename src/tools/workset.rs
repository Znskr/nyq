//! The per-session working set: files the model keeps open, rendered from
//! disk into the trailing note at request-build time (see `agent::note`).
//! Focused files show in full with line numbers, source files open as
//! outlines, and pinned files (docs, specs) always show in full.
//!
//! The set itself is session metadata (a `workset` line, latest wins, and one
//! `intent` line per recorded intent), so a resumed session restores it. The
//! rendered contents never enter the stored transcript. A note stays in later
//! requests as it was sent, so once a file was shown only its changes follow
//! ([`View::update`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};
use similar::{udiff, Algorithm};

use super::{fs, Registry, SecretRoots, Tool, ToolCtx, ToolOutput};
use crate::types::ToolSpec;

/// Shared between the agent (rendering, persistence) and the tools (updates).
pub(crate) type Shared = Arc<Mutex<Workset>>;

pub(crate) fn lock(ws: &Shared) -> MutexGuard<'_, Workset> {
    ws.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Focused,
    Outline,
    Pinned,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Focused => "focused",
            Mode::Outline => "outline",
            Mode::Pinned => "pinned",
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    /// Resolved absolute path (for reading).
    path: PathBuf,
    /// As shown to the model: relative to the workspace when inside it.
    display: String,
    mode: Mode,
    /// Last `open`/`focus` tick; drives least-recently-focused demotion.
    touched: u64,
}

/// What kind of entry an intent is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IntentKind {
    /// Stated by the model: `note_intent`, or the `intent` field of a
    /// mutating call.
    #[default]
    Action,
    /// A diagnosis the harness injected (escalation ladder rung 3).
    ApproachCorrection,
}

impl IntentKind {
    fn is_action(&self) -> bool {
        *self == IntentKind::Action
    }
}

/// One intent record (`{did, why, next}`): the session's single intent store,
/// fed by `note_intent`, by the `intent` field the task engine adds to
/// mutating tools, and by the ladder's diagnosis. Persisted as `intent`
/// lines in the session file; the fields added after v0.0.1 default when an
/// older session is loaded.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Intent {
    pub did: String,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub next: String,
    /// The tool call it was stated on; empty for `note_intent`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool: String,
    #[serde(default, skip_serializing_if = "IntentKind::is_action")]
    pub kind: IntentKind,
}

impl Intent {
    pub(crate) fn new(did: &str, why: &str, next: &str) -> Self {
        Self {
            did: did.trim().to_string(),
            why: why.trim().to_string(),
            next: next.trim().to_string(),
            ..Self::default()
        }
    }

    /// `did — because why — next: next` on one line: what the cycle
    /// detector compares.
    pub(crate) fn line(&self) -> String {
        let mut s = self.did.clone();
        if !self.why.is_empty() {
            s.push_str(" — because ");
            s.push_str(&self.why);
        }
        if !self.next.is_empty() {
            s.push_str(" — next: ");
            s.push_str(&self.next);
        }
        s
    }

    /// One bullet of the `[Recent intents]` note section.
    fn bullet(&self) -> String {
        let mut out = String::from("- ");
        if self.kind == IntentKind::ApproachCorrection {
            out.push_str("[approach correction] ");
        }
        out.push_str(&format!("did: {}", one_line(&self.did)));
        if !self.why.is_empty() {
            out.push_str(&format!(" · why: {}", one_line(&self.why)));
        }
        if !self.next.is_empty() {
            out.push_str(&format!(" · next: {}", one_line(&self.next)));
        }
        if !self.tool.is_empty() {
            out.push_str(&format!(" ({})", self.tool));
        }
        out
    }
}

#[derive(Default)]
pub(crate) struct Workset {
    files: Vec<Entry>,
    /// All intents this session (oldest first, capped at [`MAX_INTENTS`]).
    intents: Vec<Intent>,
    /// Monotonic tick for least-recently-focused ordering.
    tick: u64,
    /// `files` changed since the last `take_files_dirty`.
    files_dirty: bool,
    /// Intents not yet appended to the session file.
    pending_intents: Vec<Intent>,
    /// Intents recorded since the session started (monotonic; restored
    /// intents count too), so a reader can ask for the ones it has not seen.
    recorded: u64,
}

const MAX_ENTRIES: usize = 64;
const MAX_INTENTS: usize = 256;

/// The budgets `render` enforces, from settings.
pub(crate) struct Budgets {
    pub max_focused: usize,
    /// Token cap for rendered file contents (chars/4 estimate).
    pub max_tokens: u64,
}

impl Budgets {
    pub(crate) fn from_settings(context_window: u64) -> Self {
        let s = crate::settings::current();
        Budgets {
            max_focused: s.workset.max_focused,
            max_tokens: context_window.saturating_mul(s.workset.max_tokens_pct as u64) / 100,
        }
    }
}

fn tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Path as shown to the model: relative to `cwd` when inside it.
fn display(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd)
        .map(|r| {
            if r.as_os_str().is_empty() {
                ".".into()
            } else {
                super::slash_path(r)
            }
        })
        .unwrap_or_else(|_| super::slash_path(path))
}

impl Workset {
    /// Wipe everything (`clear_context` dropped the transcript).
    pub(crate) fn clear(&mut self) {
        *self = Workset::default();
    }

    fn touch(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    fn find(&mut self, path: &Path) -> Option<&mut Entry> {
        self.files.iter_mut().find(|e| e.path == path)
    }

    /// Add or update `path`. Returns a description of the change.
    pub(crate) fn open(&mut self, cwd: &Path, path: PathBuf, mode: Mode) -> String {
        let display = display(cwd, &path);
        let touched = self.touch();
        let verb = match self.find(&path) {
            Some(e) => {
                e.mode = mode;
                e.touched = touched;
                "updated"
            }
            None => {
                self.files.push(Entry {
                    path,
                    display: display.clone(),
                    mode,
                    touched,
                });
                if self.files.len() > MAX_ENTRIES {
                    self.files.remove(0);
                }
                "opened"
            }
        };
        self.files_dirty = true;
        format!("{verb} {display} ({})", mode.as_str())
    }

    /// `open`/`focus` path checks, identical to `read_file`'s: secret roots
    /// reject before anything is touched, then the file must exist and be a
    /// regular file.
    fn check_path(cwd: &Path, user_path: &str) -> Result<PathBuf, ToolOutput> {
        let path = resolve(cwd, user_path);
        if let Some(msg) = SecretRoots::load().reject(user_path, &path) {
            return Err(ToolOutput::err(msg.to_string()));
        }
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => Ok(path),
            Ok(m) if m.is_dir() => Err(ToolOutput::err(format!(
                "{} is a directory (use list_dir).",
                display(cwd, &path)
            ))),
            Ok(_) => Err(ToolOutput::err(format!(
                "{} is not a regular file.",
                display(cwd, &path)
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ToolOutput::err(format!(
                "file not found: {}",
                display(cwd, &path)
            ))),
            Err(e) => Err(ToolOutput::err(format!("{e}: {}", display(cwd, &path)))),
        }
    }

    /// Session-file state: `{"files": [{path, mode}]}`. Intent records ride in
    /// their own `intent` lines instead.
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "files": self.files.iter().map(|e| json!({
                "path": e.display,
                "mode": e.mode.as_str(),
            })).collect::<Vec<_>>(),
        })
    }

    /// Restore `{"files": …}` (written by [`Workset::to_json`]); paths resolve
    /// against `cwd`. Unknown/malformed entries are skipped.
    pub(crate) fn restore_files(&mut self, state: &Value, cwd: &Path) {
        let Some(files) = state.get("files").and_then(Value::as_array) else {
            return;
        };
        for f in files {
            let Some(p) = f.get("path").and_then(Value::as_str) else {
                continue;
            };
            let mode = match f.get("mode").and_then(Value::as_str) {
                Some("focused") => Mode::Focused,
                Some("pinned") => Mode::Pinned,
                _ => Mode::Outline,
            };
            let touched = self.touch();
            self.files.push(Entry {
                path: resolve(cwd, p),
                display: p.to_string(),
                mode,
                touched,
            });
        }
        self.files_dirty = false;
    }

    /// Files-state changes to persist, when any.
    pub(crate) fn take_files_dirty(&mut self) -> Option<Value> {
        self.files_dirty.then(|| {
            self.files_dirty = false;
            self.to_json()
        })
    }

    /// Append an intent record from `note_intent`.
    pub(crate) fn record_intent(&mut self, did: &str, why: &str, next: &str) {
        self.record(Intent::new(did, why, next));
    }

    /// Append an intent record (the one entry point for every source).
    pub(crate) fn record(&mut self, intent: Intent) {
        if self.intents.len() >= MAX_INTENTS {
            self.intents.remove(0);
        }
        self.intents.push(intent.clone());
        self.pending_intents.push(intent);
        self.recorded += 1;
    }

    /// Intents written since the last `take_pending_intents`.
    pub(crate) fn take_pending_intents(&mut self) -> Vec<Intent> {
        std::mem::take(&mut self.pending_intents)
    }

    /// Restore intents replayed from the session file (not pending). Only
    /// the newest [`MAX_INTENTS`] are kept, as when they were recorded.
    pub(crate) fn restore_intents(&mut self, mut intents: Vec<Intent>) {
        let extra = intents.len().saturating_sub(MAX_INTENTS);
        intents.drain(..extra);
        self.recorded = intents.len() as u64;
        self.intents = intents;
        self.pending_intents.clear();
    }

    /// How many intents were recorded so far (see [`Workset::intents_since`]).
    pub(crate) fn intents_recorded(&self) -> u64 {
        self.recorded
    }

    /// The intents recorded after the first `seen`, oldest first.
    pub(crate) fn intents_since(&self, seen: u64) -> &[Intent] {
        let new = self.recorded.saturating_sub(seen) as usize;
        &self.intents[self.intents.len().saturating_sub(new)..]
    }

    /// The newest `n` intents, oldest first.
    pub(crate) fn recent_intents(&self, n: usize) -> &[Intent] {
        &self.intents[self.intents.len().saturating_sub(n)..]
    }

    /// The `[Recent intents]` section of the trailing note: the newest `n`
    /// (none when `n` is 0 or nothing was recorded).
    pub(crate) fn render_intents(&self, n: usize) -> String {
        let recent = self.recent_intents(n);
        if recent.is_empty() {
            return String::new();
        }
        let mut out = String::from("[Recent intents]");
        for intent in recent {
            out.push('\n');
            out.push_str(&intent.bullet());
        }
        out
    }

    /// The working-set section of the trailing note, rendered **from disk**
    /// (the intents are a section of their own: [`Workset::render_intents`]).
    /// Order: outlines first, focused last. When over budget, the least
    /// recently focused files demote to outlines; if still over, entries are
    /// omitted oldest-first (outlines, then pinned, then focused).
    pub(crate) fn view(&self, budgets: &Budgets) -> View {
        // A zero token budget hides the file sections entirely.
        let show_files = budgets.max_tokens > 0;
        let mut sections: Vec<(usize, Mode, String)> = Vec::new();
        // Effective modes after the focused cap: oldest focused demote.
        let mut focused: Vec<usize> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, e)| e.mode == Mode::Focused)
            .map(|(i, _)| i)
            .collect();
        focused.sort_by_key(|i| self.files[*i].touched);
        let demote: Vec<usize> = focused
            .iter()
            .take(focused.len().saturating_sub(budgets.max_focused))
            .copied()
            .collect();
        let secrets = SecretRoots::load();
        for (i, e) in self.files.iter().enumerate().filter(|_| show_files) {
            let mode = if demote.contains(&i) {
                Mode::Outline
            } else {
                e.mode
            };
            let body = if let Some(msg) = secrets.reject(&e.display, &e.path) {
                format!("(unreadable: {msg})")
            } else {
                match mode {
                    Mode::Focused | Mode::Pinned => match fs::file_numbered(&e.path) {
                        Ok(text) => text.trim_end().to_string(),
                        Err(e) => format!("(unreadable: {})", first_line(&e.content)),
                    },
                    Mode::Outline => match fs::file_text(&e.path) {
                        Ok(text) => crate::outline::render(&e.path, &text)
                            .trim_end()
                            .to_string(),
                        Err(e) => format!("(unreadable: {})", first_line(&e.content)),
                    },
                }
            };
            sections.push((i, mode, body));
        }
        sections.sort_by_key(|(i, m, _)| {
            (
                match m {
                    Mode::Outline => 0,
                    Mode::Pinned => 1,
                    Mode::Focused => 2,
                },
                *i,
            )
        });
        // Omit until under budget: oldest outlines, then pinned, then focused.
        let mut omitted: Vec<String> = Vec::new();
        let total = |sections: &[(usize, Mode, String)]| -> u64 {
            sections.iter().map(|(_, _, b)| tokens(b)).sum()
        };
        for want in [Mode::Outline, Mode::Pinned, Mode::Focused] {
            while total(&sections) > budgets.max_tokens {
                let pos = sections
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, m, _))| *m == want)
                    .min_by_key(|(_, (i, _, _))| self.files[*i].touched)
                    .map(|(pos, _)| pos);
                match pos {
                    Some(p) => {
                        let (i, _, _) = sections.remove(p);
                        omitted.push(self.files[i].display.clone());
                    }
                    None => break,
                }
            }
        }
        View {
            files: sections
                .into_iter()
                .map(|(i, mode, body)| Shown {
                    display: self.files[i].display.clone(),
                    mode,
                    body,
                    unseen: false,
                })
                .collect(),
            omitted,
        }
    }

    #[cfg(test)]
    pub(crate) fn render(&self, budgets: &Budgets) -> String {
        self.view(budgets).render()
    }
}

/// The working set as one request shows it.
#[derive(Clone, Debug, Default)]
pub(crate) struct View {
    files: Vec<Shown>,
    /// Files left out for the token budget.
    omitted: Vec<String>,
}

#[derive(Clone, Debug)]
struct Shown {
    display: String,
    mode: Mode,
    body: String,
    /// The model was told that the file changed, not what is in it now.
    unseen: bool,
}

/// `body` without its line numbers, which shift with every insertion.
fn unnumbered(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for line in body.lines() {
        out.push_str(line.split_once('\t').map_or(line, |(_, text)| text));
        out.push('\n');
    }
    out
}

impl Shown {
    fn section(&self) -> String {
        format!(
            "## {} ({})\n{}\n",
            self.display,
            self.mode.as_str(),
            self.body
        )
    }

    /// What tells a model that last saw `old` about this version: a diff
    /// when that is much shorter. None when nothing worth telling changed.
    fn change(&self, old: Option<&Shown>) -> Option<String> {
        let Some(old) = old.filter(|o| o.mode == self.mode) else {
            return Some(self.section());
        };
        if old.body == self.body {
            return None;
        }
        if old.unseen {
            return Some(self.section());
        }
        let (was, now) = (unnumbered(&old.body), unnumbered(&self.body));
        if was == now {
            return None;
        }
        // An outline's own line numbers are the file's; a hunk header's are not.
        if self.mode != Mode::Outline {
            let diff = udiff::unified_diff(Algorithm::Myers, &was, &now, 3, None);
            if diff.len() < self.body.len() / 2 {
                return Some(format!(
                    "## {} ({}), changed since it was last shown:\n{}\n",
                    self.display,
                    self.mode.as_str(),
                    diff.trim_end()
                ));
            }
        }
        Some(self.section())
    }
}

impl View {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.omitted.is_empty()
    }

    fn omitted_line(&self) -> String {
        format!(
            "({} files omitted: {} — call `close` to make room)\n",
            self.omitted.len(),
            self.omitted.join(", ")
        )
    }

    pub(crate) fn render(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut out = String::from("[Working set]\n");
        for file in &self.files {
            out.push_str(&file.section());
        }
        if !self.omitted.is_empty() {
            out.push_str(&self.omitted_line());
        }
        out.trim_end().to_string()
    }

    /// What to tell a model that was last shown `old`: only the files that
    /// changed. `room` is the number of tokens all such updates may still
    /// use; a change beyond it is named, not shown. Empty when nothing changed.
    pub(crate) fn update(&mut self, old: &View, room: &mut u64) -> String {
        let mut out = String::new();
        for file in &mut self.files {
            let before = old.files.iter().find(|o| o.display == file.display);
            let Some(change) = file.change(before) else {
                file.unseen = before.is_some_and(|o| o.unseen);
                continue;
            };
            let size = tokens(&change);
            if size <= *room {
                *room -= size;
                out.push_str(&change);
            } else {
                file.unseen = true;
                out.push_str(&format!(
                    "## {} ({})\nNew or changed text, too long to repeat here: use `read_file` to see it.\n",
                    file.display,
                    file.mode.as_str()
                ));
            }
        }
        let shown = |view: &View, name: &str| {
            view.files.iter().any(|f| f.display == name) || view.omitted.iter().any(|o| o == name)
        };
        let gone: Vec<&str> = old
            .files
            .iter()
            .map(|f| f.display.as_str())
            .chain(old.omitted.iter().map(String::as_str))
            .filter(|name| !shown(self, name))
            .collect();
        if !gone.is_empty() {
            out.push_str(&format!(
                "No longer in the working set: {}\n",
                gone.join(", ")
            ));
        }
        if !self.omitted.is_empty() && self.omitted != old.omitted {
            out.push_str(&self.omitted_line());
        }
        if out.is_empty() {
            return out;
        }
        format!("[Working set update]\n{}", out.trim_end())
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").to_string()
}

fn one_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

// ---------------------------------------------------------------------------
// Tools

fn path_arg<'a>(args: &'a Value, tool: &str) -> Result<&'a str, ToolOutput> {
    args.get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolOutput::err(format!("{tool}: missing required argument `path`.")))
}

fn summary_path(args: &Value) -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let p = args.get("path").and_then(Value::as_str).unwrap_or(".");
    display(&cwd, &resolve(&cwd, p))
}

fn enabled() -> Option<ToolOutput> {
    (!crate::settings::current().workset.enabled).then(|| {
        ToolOutput::err("the working set is disabled (workset.enabled = false in settings).")
    })
}

fn list_lines(ws: &Workset) -> Vec<String> {
    ws.files
        .iter()
        .map(|e| format!("{} ({})", e.display, e.mode.as_str()))
        .collect()
}

struct Open;

#[async_trait::async_trait]
impl Tool for Open {
    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::reads_only()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "open".into(),
            description: "Add a file to the session working set: you are shown its current disk \
                contents, and what changed whenever they change. `mode` is \
                `focused` (full text with line numbers), `outline` (signatures and types only), \
                or `pinned` (full text, for docs and specs). Default: outline for source files, \
                pinned otherwise. Use `focus` to read a file in full and `close` to drop one."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root or absolute."},
                    "mode": {"type": "string", "enum": ["focused", "outline", "pinned"], "description": "How to show the file (default: outline for source, pinned otherwise)."}
                },
                "required": ["path"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        super::outside_path_arg(cwd, args) || super::likely_secret_path_arg(args, cwd)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(e) = enabled() {
            return e;
        }
        let p = match path_arg(&args, "open") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = match Workset::check_path(&ctx.cwd, p) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let mode = match args.get("mode").and_then(Value::as_str) {
            Some("focused") => Mode::Focused,
            Some("outline") => Mode::Outline,
            Some("pinned") => Mode::Pinned,
            Some(other) => {
                return ToolOutput::err(format!(
                    "open: unknown mode `{other}` (expected focused, outline or pinned)."
                ))
            }
            None => {
                if crate::outline::is_source(&path) {
                    Mode::Outline
                } else {
                    Mode::Pinned
                }
            }
        };
        let msg = lock(&ctx.workset).open(&ctx.cwd, path.clone(), mode);
        // The file is shown to the model from now on: it counts as read
        // for the read-before-edit guard.
        ctx.file_ledger.note(&path);
        ToolOutput::ok(msg)
    }
}

struct Focus;

#[async_trait::async_trait]
impl Tool for Focus {
    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::reads_only()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "focus".into(),
            description: "Show a working-set file in full with line numbers (opens it focused \
                when it is not in the set). Only a limited number of files stay focused at once; \
                the rest render as outlines."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root or absolute."}
                },
                "required": ["path"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        super::outside_path_arg(cwd, args) || super::likely_secret_path_arg(args, cwd)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(e) = enabled() {
            return e;
        }
        let p = match path_arg(&args, "focus") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = match Workset::check_path(&ctx.cwd, p) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let msg = lock(&ctx.workset).open(&ctx.cwd, path.clone(), Mode::Focused);
        // Shown in full from now on: it counts as read for the guard.
        ctx.file_ledger.note(&path);
        ToolOutput::ok(
            msg.replacen("opened", "focused", 1)
                .replacen("updated", "focused", 1),
        )
    }
}

struct Unfocus;

#[async_trait::async_trait]
impl Tool for Unfocus {
    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::none()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "unfocus".into(),
            description: "Demote a focused working-set file back to an outline (signatures and \
                types only), freeing focused space without closing it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root or absolute."}
                },
                "required": ["path"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        super::outside_path_arg(cwd, args)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(e) = enabled() {
            return e;
        }
        let p = match path_arg(&args, "unfocus") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = resolve(&ctx.cwd, p);
        let mut ws = lock(&ctx.workset);
        match ws.files.iter().position(|e| e.path == path) {
            Some(i) => {
                let (focused, display, mode) = {
                    let e = &ws.files[i];
                    (e.mode == Mode::Focused, e.display.clone(), e.mode)
                };
                if focused {
                    ws.files[i].mode = Mode::Outline;
                    ws.files_dirty = true;
                    ToolOutput::ok(format!("unfocused {display}"))
                } else {
                    ToolOutput::ok(format!("{display} is not focused ({})", mode.as_str()))
                }
            }
            None => ToolOutput::err(format!(
                "unfocus: {} is not in the working set.",
                display(&ctx.cwd, &path)
            )),
        }
    }
}

struct Close;

#[async_trait::async_trait]
impl Tool for Close {
    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::none()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "close".into(),
            description: "Remove a file from the working set so it stops rendering into every \
                request. Close files you no longer need when the working set is over budget."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File path, relative to the workspace root or absolute."}
                },
                "required": ["path"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        summary_path(args)
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(e) = enabled() {
            return e;
        }
        let p = match path_arg(&args, "close") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = resolve(&ctx.cwd, p);
        let mut ws = lock(&ctx.workset);
        match ws.files.iter().position(|e| e.path == path) {
            Some(i) => {
                let e = ws.files.remove(i);
                ws.files_dirty = true;
                ToolOutput::ok(format!("closed {}", e.display))
            }
            None => ToolOutput::err(format!(
                "close: {} is not in the working set.",
                display(&ctx.cwd, &path)
            )),
        }
    }
}

struct WorksetList;

#[async_trait::async_trait]
impl Tool for WorksetList {
    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::reads_only()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "workset".into(),
            description: "List the files in the working set and their modes (focused, outline, \
                pinned). Contents are read from disk on every request, so these entries are \
                always current."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn summary(&self, _: &Value) -> String {
        String::new()
    }

    async fn run(&self, _: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(e) = enabled() {
            return e;
        }
        let lines = list_lines(&lock(&ctx.workset));
        if lines.is_empty() {
            ToolOutput::ok("the working set is empty.")
        } else {
            ToolOutput::ok(lines.join("\n"))
        }
    }
}

struct NoteIntent;

#[async_trait::async_trait]
impl Tool for NoteIntent {
    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::none()
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "note_intent".into(),
            description: "Record what you just did and why (`did`, `why`, `next`). The recent \
                intents are shown back to you each request so you keep your train of thought \
                across context compaction."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "did": {"type": "string", "description": "What you just did or changed."},
                    "why": {"type": "string", "description": "The reason for doing it."},
                    "next": {"type": "string", "description": "What you plan to do next (optional)."}
                },
                "required": ["did", "why"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        args.get("did")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let (Some(did), Some(why)) = (
            args.get("did").and_then(Value::as_str),
            args.get("why").and_then(Value::as_str),
        ) else {
            return ToolOutput::err("note_intent: missing required arguments `did` and `why`.");
        };
        if did.trim().is_empty() {
            return ToolOutput::err("note_intent: `did` must not be empty.");
        }
        let next = args.get("next").and_then(Value::as_str).unwrap_or("");
        lock(&ctx.workset).record_intent(did, why, next);
        ToolOutput::ok("noted")
    }
}

/// The working-set tools; absent entirely when `workset.enabled` is off so
/// they are neither listed nor callable.
pub fn register(r: &mut Registry) {
    if !crate::settings::current().workset.enabled {
        return;
    }
    r.add(Box::new(Open));
    r.add(Box::new(Focus));
    r.add(Box::new(Unfocus));
    r.add(Box::new(Close));
    r.add(Box::new(WorksetList));
    r.add(Box::new(NoteIntent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &Path, ws: &Shared) -> ToolCtx {
        ToolCtx {
            cwd: dir.to_path_buf(),
            cancel: CancellationToken::new(),
            workset: Arc::clone(ws),
            ..Default::default()
        }
    }

    fn run(tool: &dyn Tool, args: Value, dir: &Path, ws: &Shared) -> ToolOutput {
        futures::executor::block_on(tool.run(args, &ctx(dir, ws)))
    }

    #[test]
    fn an_update_shows_only_what_changed_and_stays_within_its_room() {
        let view = |body: &str, mode| View {
            files: vec![Shown {
                display: "a.rs".into(),
                mode,
                body: body.into(),
                unseen: false,
            }],
            omitted: Vec::new(),
        };
        let numbered = |lines: &[String]| -> String {
            let lines = lines.iter().enumerate();
            lines.map(|(i, l)| format!("{:>6}\t{l}\n", i + 1)).collect()
        };
        let mut lines: Vec<String> = (0..60).map(|n| format!("let x{n} = {n};")).collect();
        let first = view(&numbered(&lines), Mode::Focused);
        let mut room = 100;
        assert_eq!(first.clone().update(&first, &mut room), "");

        // A new first line shifts every number, but is one line of diff.
        lines.insert(0, "use std;".into());
        let mut second = view(&numbered(&lines), Mode::Focused);
        let update = second.update(&first, &mut room);
        assert!(update.contains("+use std;"), "{update}");
        assert!(!update.contains("let x30"), "{update}");
        assert!(room < 100);

        // Beyond the room a change is named once, and later shown whole or
        // not at all: a diff would be against text the model never saw.
        room = 0;
        lines[40] = "changed".into();
        let mut third = view(&numbered(&lines), Mode::Focused);
        assert!(third.update(&second, &mut room).contains("read_file"));
        let mut fourth = third.clone();
        assert_eq!(fourth.update(&third, &mut room), "");
        lines[41] = "changed too".into();
        room = 10_000;
        let update = view(&numbered(&lines), Mode::Focused).update(&fourth, &mut room);
        assert!(update.contains("let x30"), "{update}");

        // An outline whose lines only moved says nothing new.
        let old = view("     1\tfn a() { … }\n", Mode::Outline);
        let mut moved = view("     9\tfn a() { … }\n", Mode::Outline);
        assert_eq!(moved.update(&old, &mut room), "");
        let update = View::default().update(&old, &mut room);
        assert!(update.contains("No longer in the working set: a.rs"));
    }

    #[test]
    fn open_defaults_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("spec.md"), "# spec\n").unwrap();
        let ws = Shared::default();
        let out = run(&Open, json!({"path": "a.rs"}), dir.path(), &ws);
        assert_eq!(out.content, "opened a.rs (outline)");
        let out = run(&Open, json!({"path": "spec.md"}), dir.path(), &ws);
        assert_eq!(out.content, "opened spec.md (pinned)");
        let out = run(
            &Open,
            json!({"path": "a.rs", "mode": "focused"}),
            dir.path(),
            &ws,
        );
        assert_eq!(out.content, "updated a.rs (focused)");
        assert!(
            run(
                &Open,
                json!({"path": "a.rs", "mode": "bogus"}),
                dir.path(),
                &ws
            )
            .is_error
        );
        assert!(run(&Open, json!({"path": "missing.rs"}), dir.path(), &ws).is_error);
        assert!(run(&Open, json!({"path": "."}), dir.path(), &ws).is_error);
        let lines = {
            let ws = lock(&ws);
            list_lines(&ws)
        };
        assert_eq!(lines, vec!["a.rs (focused)", "spec.md (pinned)"]);
    }

    /// A file opened or focused in the working set is shown to the model,
    /// so it counts as read for the read-before-edit guard.
    #[test]
    fn open_and_focus_count_as_reads_for_the_edit_guard() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        let ws = Shared::default();
        let c = ctx(dir.path(), &ws);
        let check = |p: &str| c.file_ledger.check("edit_file", &dir.path().join(p));
        assert!(check("a.rs").is_err() && check("b.rs").is_err());
        let out = futures::executor::block_on(Open.run(json!({"path": "a.rs"}), &c));
        assert!(!out.is_error, "{}", out.content);
        assert!(check("a.rs").is_ok());
        let out = futures::executor::block_on(Focus.run(json!({"path": "b.rs"}), &c));
        assert!(!out.is_error, "{}", out.content);
        assert!(check("b.rs").is_ok());
        // A failed open notes nothing.
        let out = futures::executor::block_on(Open.run(json!({"path": "c.rs"}), &c));
        assert!(out.is_error);
        std::fs::write(dir.path().join("c.rs"), "fn c() {}\n").unwrap();
        assert!(check("c.rs").is_err());
    }

    #[test]
    fn focus_unfocus_close() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let ws = Shared::default();
        // focus opens the file if needed.
        run(&Focus, json!({"path": "a.rs"}), dir.path(), &ws);
        assert_eq!(lock(&ws).files[0].mode, Mode::Focused);
        run(&Unfocus, json!({"path": "a.rs"}), dir.path(), &ws);
        assert_eq!(lock(&ws).files[0].mode, Mode::Outline);
        run(&Close, json!({"path": "a.rs"}), dir.path(), &ws);
        assert!(lock(&ws).files.is_empty());
        assert!(run(&Close, json!({"path": "a.rs"}), dir.path(), &ws).is_error);
        assert!(run(&Unfocus, json!({"path": "a.rs"}), dir.path(), &ws).is_error);
    }

    #[test]
    fn files_dirty_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let ws = Shared::default();
        {
            let mut w = lock(&ws);
            assert!(w.take_files_dirty().is_none());
        }
        run(&Open, json!({"path": "a.rs"}), dir.path(), &ws);
        let state = lock(&ws).take_files_dirty().unwrap();
        assert!(lock(&ws).take_files_dirty().is_none());
        let mut restored = Workset::default();
        restored.restore_files(&state, dir.path());
        assert_eq!(restored.files.len(), 1);
        assert_eq!(restored.files[0].display, "a.rs");
        assert_eq!(restored.files[0].mode, Mode::Outline);
    }

    #[test]
    fn note_intent_records_and_drains() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Shared::default();
        let out = run(
            &NoteIntent,
            json!({"did": "added tests", "why": "coverage", "next": "commit"}),
            dir.path(),
            &ws,
        );
        assert_eq!(out.content, "noted");
        assert!(run(&NoteIntent, json!({"did": "x"}), dir.path(), &ws).is_error);
        let pending = lock(&ws).take_pending_intents();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].did, "added tests");
        assert!(lock(&ws).take_pending_intents().is_empty());
    }

    #[test]
    fn render_orders_and_demotes() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(
                dir.path().join(format!("f{i}.rs")),
                format!("fn f{i}() {{\n    body\n}}\n"),
            )
            .unwrap();
        }
        let mut ws = Workset::default();
        ws.open(dir.path(), dir.path().join("f0.rs"), Mode::Focused);
        ws.open(dir.path(), dir.path().join("f1.rs"), Mode::Focused);
        ws.open(dir.path(), dir.path().join("f2.rs"), Mode::Outline);
        let budgets = Budgets {
            max_focused: 1,
            max_tokens: 1_000_000,
        };
        let note = ws.render(&budgets);
        // f0 is the least recently focused → demoted; f1 stays focused.
        let f0 = note.find("f0.rs").unwrap();
        let f1 = note.find("f1.rs").unwrap();
        assert!(f0 < f1, "{note}");
        assert!(note.contains("f0.rs (outline)"), "{note}");
        assert!(note.contains("f1.rs (focused)"), "{note}");
        // Outlines elide bodies; the focused file shows it in full.
        assert!(note.contains("fn f0() { … }"), "{note}");
        assert!(note.contains("fn f2() { … }"), "{note}");
        assert!(note.contains("    body"), "{note}");
    }

    #[test]
    fn render_omits_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(4000);
        std::fs::write(dir.path().join("a.md"), &big).unwrap();
        std::fs::write(dir.path().join("b.md"), &big).unwrap();
        let mut ws = Workset::default();
        ws.open(dir.path(), dir.path().join("a.md"), Mode::Pinned);
        ws.open(dir.path(), dir.path().join("b.md"), Mode::Pinned);
        let budgets = Budgets {
            max_focused: 4,
            max_tokens: 100,
        };
        let note = ws.render(&budgets);
        assert!(note.contains("files omitted"), "{note}");
        assert!(note.contains("`close`"), "{note}");
    }

    #[test]
    fn render_recent_intents() {
        let mut ws = Workset::default();
        for i in 0..10 {
            ws.record_intent(&format!("did{i}"), "w", "n");
        }
        // The working set alone never carries the intents.
        let files = ws.render(&Budgets {
            max_focused: 4,
            max_tokens: 1000,
        });
        assert!(!files.contains("[Recent intents]"), "{files}");
        let note = ws.render_intents(3);
        assert!(note.starts_with("[Recent intents]"), "{note}");
        assert!(note.contains("did: did9"), "{note}");
        assert!(note.contains("did: did7"), "{note}");
        assert!(!note.contains("did: did6"), "{note}");
        assert_eq!(ws.render_intents(0), "");
        assert_eq!(Workset::default().render_intents(3), "");
    }

    #[test]
    fn intents_carry_tool_and_kind_and_roundtrip_old_records() {
        let mut ws = Workset::default();
        ws.record(Intent {
            tool: "edit_file".into(),
            ..Intent::new("fix a", "it is wrong", "")
        });
        ws.record(Intent {
            kind: IntentKind::ApproachCorrection,
            ..Intent::new("create the file first", "repeated failures", "")
        });
        let note = ws.render_intents(5);
        assert!(
            note.contains("- did: fix a · why: it is wrong (edit_file)"),
            "{note}"
        );
        assert!(
            note.contains("- [approach correction] did: create the file first"),
            "{note}"
        );
        // Session lines: the new fields are omitted when default, and an
        // old record (did/why/next only) still loads.
        let saved: Vec<Value> = ws
            .take_pending_intents()
            .iter()
            .map(|i| serde_json::to_value(i).unwrap())
            .collect();
        assert_eq!(
            saved[0],
            json!({"did": "fix a", "why": "it is wrong", "next": "", "tool": "edit_file"})
        );
        assert_eq!(saved[1]["kind"], "approach_correction");
        let old: Intent = serde_json::from_value(json!({"did": "d", "why": "w"})).unwrap();
        assert_eq!(
            (old.kind, old.tool.as_str(), old.next.as_str()),
            (IntentKind::Action, "", "")
        );
    }

    #[test]
    fn readers_see_only_new_intents_and_restore_keeps_the_newest() {
        let mut ws = Workset::default();
        ws.record_intent("a", "", "");
        let seen = ws.intents_recorded();
        ws.record_intent("b", "", "");
        ws.record_intent("c", "", "");
        let new: Vec<&str> = ws
            .intents_since(seen)
            .iter()
            .map(|i| i.did.as_str())
            .collect();
        assert_eq!(new, ["b", "c"]);
        assert!(ws.intents_since(ws.intents_recorded()).is_empty());
        let many: Vec<Intent> = (0..MAX_INTENTS + 10)
            .map(|i| Intent::new(&i.to_string(), "", ""))
            .collect();
        ws.restore_intents(many);
        assert_eq!(ws.recent_intents(usize::MAX).len(), MAX_INTENTS);
        assert_eq!(ws.recent_intents(1)[0].did, (MAX_INTENTS + 9).to_string());
        assert!(ws.take_pending_intents().is_empty());
    }
}
