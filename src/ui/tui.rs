//! Inline terminal UI. The transcript is printed into the normal
//! scrollback; below it a pane stays pinned to the bottom with the streaming
//! line, the running tool group, a status line, queued messages, the input
//! (always accepting text, even while the agent works), menus, and a footer.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{cursor, execute, queue, terminal};
use nu_ansi_term::Style;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use unicode_width::UnicodeWidthChar;

use super::chrome::{self, Mark};
use super::editor::{Action, Editor};
use super::instances::{self, State};
use super::keys::{KeyAction, Keymap};
use super::render::{
    escape_len, file_url, is_table_sep, link, looks_like_diff, numbered_diff, one_line,
    sanitize_text, table, table_cells, truncate, visible_width, wrap_row, Fence, Markdown,
};
use super::statusline::{tilde, tokens};
use super::theme::{fg, BLUE, BRIGHT, FAINT, GRAY, GREEN, MID, RED, YELLOW};
use crate::agent::{Approval, ApprovalRequest, Approver, Steering, Ui};
use crate::instance::Id;
use crate::models::ModelChoice;
use crate::session::{history::Unsent, Meta};
use crate::textsafe::CONTROL_WARNING;
use crate::tools::ToolOutput;
use crate::types::{Item, StreamEvent, Usage};

const MAX_PREVIEW: usize = 14;
/// The working-line label between an interrupt and the end of the turn.
const STOPPING: &str = "Stopping";
const MENU_ROWS: usize = 8;
/// Rows of a running command's output shown live.
const LIVE_OUTPUT_ROWS: usize = 5;
/// Diff rows shown under an edit before the rest is folded.
const INLINE_DIFF_ROWS: usize = 12;
/// How long a second Esc counts as "twice".
const INTERRUPT_WINDOW: Duration = Duration::from_secs(3);
/// How long a second quit or `/close` counts as confirming the first.
const CONFIRM_WINDOW: Duration = Duration::from_secs(10);
/// Rows kept for repainting after a resize.
const RECENT_ROWS: usize = 1000;

/// What the app loop receives from the input task.
pub enum Command {
    Submit(String),
    /// A model picked in the switcher, with the effort and speed for it.
    SetModel(ModelChoice, crate::models::ModelArgs),
    /// A session picked in the resume picker (its id).
    Resume(String),
    /// Ctrl+T: next reasoning effort.
    CycleEffort,
    /// Shift+Tab: next permission mode, for this session.
    CyclePermissionMode,
    /// A session setting changed in the settings menu (effort, fast, permission).
    Setting(crate::settings::Id, String),
    /// A mode picked in the `/permissions` menu (`ask`, `auto`, or `yolo`).
    SetPermissionMode(String),
    /// Ctrl+G: relaunch the installed upgrade on this conversation.
    ApplyUpgrade,
    Exit,
    /// This conversation was closed from the instance list, or nyq quits.
    Close,
}

/// What the input task does for a screen once it let go of it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Request {
    Switch(Id),
    /// Show a conversation under the list, which stays open.
    Preview(Id, InstanceMenu),
    Launch,
    Close(Id),
}

/// The instance list (`/instances`), over whatever the screen shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InstanceMenu {
    selected: Id,
    /// The conversation it was opened on; leaving the list returns there.
    origin: Id,
    /// What was typed after `/`.
    filter: Option<String>,
    /// Delete was pressed once on it; again closes it.
    armed: Option<Id>,
}

impl InstanceMenu {
    /// The conversations under the filter, with their numbers.
    fn visible(&self) -> Vec<(usize, instances::Row)> {
        let words: Vec<String> = self
            .filter
            .iter()
            .flat_map(|f| f.split_whitespace())
            .map(str::to_lowercase)
            .collect();
        let mut rows: Vec<_> = instances::rows().into_iter().enumerate().collect();
        rows.retain(|(_, r)| {
            let text = format!("{} {} {} {}", r.id, r.title, r.model, r.status());
            super::menu::matches(&text, &words)
        });
        rows
    }
}

/// The terminal, for the screen that is on it. Whatever a screen in the
/// background writes is dropped here; [`Screen::show`] draws it later.
struct Out {
    on: bool,
    to: crate::record_tape::Output,
}

impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.on {
            self.to.write(bytes)
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        if self.on {
            self.to.flush()
        } else {
            Ok(())
        }
    }
}

/// An image waiting to be sent with the next message.
pub struct Attachment {
    /// The number in its `[Image #N]` token.
    pub id: usize,
    pub label: String,
    pub image: crate::types::Image,
}

impl Attachment {
    pub fn token(&self) -> String {
        format!("[Image #{}]", self.id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Queued {
    Steer,
    /// Brings an image or a skill: ends the running turn and starts the next.
    NextTurn,
    FollowUp,
}

#[derive(Clone, Default)]
pub struct Footer {
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    pub sandbox: String,
    /// `ask`, `auto`, or `yolo`. Empty hides the segment.
    pub permission_mode: String,
    pub usage: Usage,
    pub context_tokens: u64,
    pub context_window: u64,
    /// Fast mode is on.
    pub fast: bool,
    pub branch: Option<String>,
    pub segments: crate::settings::StatusLine,
    /// Efforts the current model supports, for the settings menu.
    pub efforts: Vec<String>,
    pub fast_supported: bool,
    /// Models the current provider listed, for the classifier setting.
    pub models: Vec<String>,
    /// The session title (renamed, or the first prompt); also the window title.
    pub title: String,
    /// Status texts set by extensions (`status/set`).
    pub extensions: Vec<String>,
    /// MCP servers that need the user (`linear needs login`).
    pub mcp: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    Text,
    Reasoning,
    Tools,
    User,
    Info,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Ok,
    Failed,
}

struct ToolRow {
    tool: String,
    verb: String,
    target: String,
    note: String,
    detail: Vec<String>,
    status: Status,
    /// The change an edit or write made (a unified diff), shown inline.
    diff: Option<String>,
    started: Instant,
    /// How long the call took, once it finished.
    took: Option<Duration>,
}

struct PendingApproval {
    title: String,
    /// Sanitized preview. Wrapped to the terminal width unless `prewrapped`.
    lines: Vec<String>,
    /// Diff rows are already display width; plain text is wrapped while painting.
    prewrapped: bool,
    scroll: usize,
    /// What "always" grants; None when the call can't be scoped.
    rule: Option<String>,
    /// The raw rule "always, and save" writes to permissions.json; None hides `s`.
    save_rule: Option<String>,
    /// Always is the explicit session trust decision, not a tool grant.
    trust_session: bool,
    /// Who asks when it isn't the main agent, e.g. "subagent · Count files".
    origin: Option<String>,
    /// A note for the model, typed after Tab; sent with the answer.
    note: String,
    /// Keys go to `note` (Tab or Enter returns to the choices).
    noting: bool,
    /// The choice picked with the arrows; Enter confirms it. None at first,
    /// so a stray Enter never approves.
    selected: Option<usize>,
    /// The whole preview for the full-screen review, when it doesn't fit.
    review: Option<String>,
    reply: oneshot::Sender<(Approval, Option<String>)>,
}

/// The approval choices: key, answer and label.
fn approval_choices(a: &PendingApproval) -> Vec<(char, Approval, String)> {
    let always = if a.trust_session {
        "Trust untrusted context for this session".to_string()
    } else {
        match &a.rule {
            Some(r) => format!("Always allow {r}"),
            None => "Always: can't be scoped to a rule here, approves once".into(),
        }
    };
    let mut choices = vec![('y', Approval::Yes, "Yes, once".to_string())];
    if let Some(r) = &a.save_rule {
        let save_label = if a.trust_session {
            format!("Always allow this exact action, and save `{r}` to permissions.json")
        } else {
            format!("Save this exact action, same arguments only, as `{r}` in permissions.json")
        };
        choices.push(('s', Approval::AlwaysSave, save_label));
        if !a.trust_session {
            choices.push((
                'l',
                Approval::AlwaysSaveLocal,
                format!("Save this exact action, same arguments only, as `{r}` for this workspace"),
            ));
        }
    }
    choices.push(('a', Approval::Always, always));
    choices.push(('n', Approval::No, "No, tell nyq what to do instead".into()));
    choices
}

struct PendingQuestion {
    question: String,
    options: Vec<String>,
    selected: usize,
    /// A menu (`/setup`, `/login`): shown under this title, no typed answers.
    menu: Option<String>,
    reply: oneshot::Sender<Option<String>>,
}

/// A one-line setup prompt: never in history; API keys are masked.
struct PendingSecret {
    masked: bool,
    prompt: String,
    text: String,
    reply: oneshot::Sender<Option<String>>,
}

struct MenuItem {
    label: String,
    detail: String,
    tag: String,
}

/// The model switcher.
struct ModelMenu {
    choices: Vec<ModelChoice>,
    tabs: Vec<String>,
    tab: usize,
    filter: String,
    selected: usize,
    loading: bool,
    warnings: Vec<String>,
    /// A model is chosen; its effort and speed are next.
    steps: Option<super::model_steps::Steps>,
}

impl ModelMenu {
    fn visible(&self) -> Vec<&ModelChoice> {
        let tab = &self.tabs[self.tab];
        crate::models::search(
            self.choices
                .iter()
                .filter(|c| tab == "All" || &c.provider == tab),
            &self.filter,
        )
    }
}

/// The session picker (`/resume`, `nyq -r`).
struct SessionMenu {
    /// Most recently active first, without the current session.
    sessions: Vec<Meta>,
    /// Ids of the sessions started in this workspace.
    local: std::collections::HashSet<String>,
    /// Show every workspace's sessions (Tab toggles).
    all: bool,
    filter: String,
    selected: usize,
}

impl SessionMenu {
    fn new(mut sessions: Vec<Meta>, cwd: &std::path::Path, current: Option<&str>) -> Self {
        sessions.retain(|m| Some(m.id.as_str()) != current);
        sessions.sort_by_key(|m| std::cmp::Reverse(m.updated));
        let local: std::collections::HashSet<String> = sessions
            .iter()
            .filter(|m| crate::session::same_cwd(&m.cwd, cwd))
            .map(|m| m.id.clone())
            .collect();
        Self {
            all: local.is_empty(),
            sessions,
            local,
            filter: String::new(),
            selected: 0,
        }
    }

    fn visible(&self) -> Vec<&Meta> {
        let f = self.filter.to_lowercase();
        self.sessions
            .iter()
            .filter(|m| self.all || self.local.contains(&m.id))
            .filter(|m| {
                f.is_empty()
                    || m.title.to_lowercase().contains(&f)
                    || m.preview.to_lowercase().contains(&f)
                    || m.cwd.to_string_lossy().to_lowercase().contains(&f)
                    || m.id.starts_with(&f)
            })
            .collect()
    }
}

/// "5m ago"-style age of `then` at `now`.
fn ago(then: chrono::DateTime<chrono::Utc>, now: chrono::DateTime<chrono::Utc>) -> String {
    let secs = (now - then).num_seconds().max(0);
    match secs {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        86_400..=604_799 => format!("{}d ago", secs / 86_400),
        604_800..=2_591_999 => format!("{}w ago", secs / 604_800),
        _ => then
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string(),
    }
}

pub struct Screen {
    /// The conversation this screen belongs to.
    instance: Id,
    out: Out,
    /// Rows printed while another conversation was on screen.
    missed: usize,
    /// It is closing: nothing can be asked on it any more.
    closing: bool,
    request: Option<Request>,
    instances: Option<InstanceMenu>,
    /// How the last turn ended, when nobody was looking.
    ended: Option<State>,
    /// When quitting, or closing this conversation, needed a second try.
    quit_armed: Option<Instant>,
    close_armed: Option<Instant>,
    width: usize,
    height: usize,
    /// Rows of the pane currently on screen and the cursor's row within it.
    pane_rows: usize,
    cursor_row: usize,
    live: String,
    live_block: Block,
    last_block: Block,
    md: Markdown,
    fence: Option<Fence>,
    /// The latest rows printed to the scrollback, unwrapped, for repainting
    /// the screen at a new width after a resize.
    recent: std::collections::VecDeque<String>,
    /// The window title last set, to send it only when it changes.
    window_title: String,
    /// Markdown table lines held back until the table ends (column widths
    /// depend on every row); a lone line with `|` is a candidate header.
    table: Vec<String>,
    busy: Option<(String, Instant)>,
    /// Time this turn spent waiting on an approval or question (the clock
    /// stops), and when the current wait began.
    paused: Duration,
    pause_start: Option<Instant>,
    /// The running compaction: the share written and when it began. The turn
    /// clock stops meanwhile.
    compacting: Option<(u8, Instant)>,
    /// This turn's tool calls by kind, and its tokens (in, out).
    tally: Vec<(&'static str, usize)>,
    turn_tokens: (u64, u64),
    thinking_since: Option<Instant>,
    frame: usize,
    pub editor: Editor,
    queue: Vec<(Queued, String)>,
    /// The transcript next to which waiting messages are saved.
    pub session: Option<PathBuf>,
    /// How many are saved there now.
    queue_saved: usize,
    /// Woken when a message is queued (see [`TuiSteering`]).
    queued: Arc<tokio::sync::Notify>,
    /// Held while an approval is open: a subagent and the main agent may both
    /// want one, and neither may replace the other's.
    approving: Arc<tokio::sync::Mutex<()>>,
    approval: Option<PendingApproval>,
    question: Option<PendingQuestion>,
    /// Escape was pressed once on a typed answer; again clears it.
    clear_armed: bool,
    /// Bumped when an approval or question is drawn, so the input task can
    /// discard keys that were already buffered.
    modal_gen: u64,
    /// When Esc was pressed once during a turn; a second press interrupts it.
    interrupt_armed: Option<Instant>,
    secret: Option<PendingSecret>,
    tools: Vec<ToolRow>,
    menu: Option<ModelMenu>,
    sessions: Option<SessionMenu>,
    picker: Option<super::picker::Picker>,
    usage: Option<super::usage_menu::UsageMenu>,
    settings: Option<super::settings::SettingsMenu>,
    modes: Option<super::mode_menu::ModeMenu>,
    themes: Option<super::theme_menu::ThemeMenu>,
    efforts: Option<super::effort_menu::EffortMenu>,
    help: Option<super::help_menu::HelpMenu>,
    /// Key bindings for the global actions (the editor holds its own copy).
    keys: Arc<Keymap>,
    skills: Option<super::skills_menu::SkillsMenu>,
    /// The `/tools` menu (with `--debug`).
    tools_menu: Option<super::tools_menu::ToolsMenu>,
    mcp_menu: Option<super::mcp_menu::McpMenu>,
    /// Everything shown so far, for the transcript viewer.
    pub log: super::transcript::Log,
    viewer: Option<super::transcript::Viewer>,
    /// What the viewer shows instead of the log: an approval's full preview.
    review: Option<super::transcript::Log>,
    /// Scrollback rows held while the viewer covers the screen.
    deferred: Vec<String>,
    /// Images for the next message.
    pub attachments: Vec<Attachment>,
    /// Ctrl+V asked for a clipboard image (read by the input task).
    clipboard_request: bool,
    /// Open the model switcher during a turn; the input task does it.
    models_request: bool,
    /// Workspace files for the `@` picker, indexed on first use.
    files: Option<Vec<String>>,
    file_selected: usize,
    /// Esc closed the `@` picker for the word being typed.
    files_closed: bool,
    slash_selected: usize,
    /// Arrow keys moved the slash selection since the last edit.
    slash_moved: bool,
    pub footer: Footer,
    cancel: Option<CancellationToken>,
    /// The last prompt saved to the history file (repeats are not saved again).
    last_prompt: Option<String>,
    /// A one-off hint shown in the status area until the next key.
    hint: Option<String>,
    home: PathBuf,
    /// The background auto-upgrade, when it runs in this session.
    pub upgrader: Option<Arc<crate::auto_upgrade::Upgrader>>,
}

/// The screen of the running code's conversation, if the TUI is running. It
/// may be in the background.
pub fn active() -> Option<Arc<Mutex<Screen>>> {
    instances::active()
}

pub(super) fn lock(s: &Arc<Mutex<Screen>>) -> MutexGuard<'_, Screen> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts or ends a synchronized update; nothing with `SYNC_UPDATES=off`,
/// for terminals and multiplexers that handle them badly.
struct Sync(bool);
impl crossterm::Command for Sync {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        static ON: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| sync_wanted(std::env::var("SYNC_UPDATES").ok().as_deref()));
        match (*ON, self.0) {
            (false, _) => Ok(()),
            (true, true) => terminal::BeginSynchronizedUpdate.write_ansi(f),
            (true, false) => terminal::EndSynchronizedUpdate.write_ansi(f),
        }
    }
    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        Ok(())
    }
}
fn sync_wanted(value: Option<&str>) -> bool {
    !matches!(value.map(str::trim), Some("off" | "0" | "false" | "no"))
}

fn paint(style: Style, s: &str) -> String {
    if s.is_empty() {
        String::new()
    } else {
        style.paint(s).to_string()
    }
}

/// Soft-wrap plain text into rows of at most `width` columns.
/// Cut a possibly-styled row to `width` columns, keeping escape sequences.
pub(super) fn clip_width(s: &str, width: usize) -> String {
    if width == 0 || visible_width(s) <= width {
        return if width == 0 {
            String::new()
        } else {
            s.to_string()
        };
    }
    let limit = width - 1;
    let mut out = String::new();
    let mut w = 0;
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == '\x1b' {
            let n = escape_len(rest);
            out.push_str(&rest[..n]);
            rest = &rest[n..];
            continue;
        }
        let cw = c.width().unwrap_or(0);
        if w + cw > limit {
            break;
        }
        w += cw;
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out.push('…');
    // A cut can land inside a styled span or link and drop its end, so later
    // rows keep the last color. Put the resets back when the source used escapes.
    if s.contains("\x1b]8;") {
        out.push_str("\x1b]8;;\x1b\\");
    }
    if s.contains('\x1b') {
        out.push_str("\x1b[0m");
    }
    out
}

/// One listing row, with terminal controls removed before it is painted.
fn list_row(line: &str, width: usize) -> String {
    let line = sanitize_text(line);
    paint(fg(MID), &truncate(&format!("  {line}"), width))
}

/// Header plus a filter that cannot grow past the terminal width.
fn fit_header(prefix: String, filter: &str, placeholder: bool, width: usize) -> String {
    let room = width.saturating_sub(visible_width(&prefix));
    let style = if placeholder { fg(FAINT) } else { fg(MID) };
    format!("{prefix}{}", paint(style, &truncate(filter, room)))
}

/// Steering texts, leaving slash commands in `queue` for the app loop.
fn is_slash_command(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

/// How many queued messages come before one that must wait for the app loop.
fn steerable(queue: &[(Queued, String)]) -> usize {
    queue
        .iter()
        .position(|(k, t)| *k == Queued::NextTurn || is_slash_command(t))
        .unwrap_or(queue.len())
}

/// Whether the running turn should stop what it does for a queued message.
fn steers(queue: &[(Queued, String)]) -> bool {
    next_turn_waits(queue)
        || queue[..steerable(queue)]
            .iter()
            .any(|(k, _)| *k == Queued::Steer)
}

fn next_turn_waits(queue: &[(Queued, String)]) -> bool {
    queue.iter().any(|(k, _)| *k == Queued::NextTurn)
}

fn take_steer_texts(queue: &mut Vec<(Queued, String)>) -> Vec<String> {
    let end = steerable(queue);
    let (steer, rest): (Vec<_>, Vec<_>) =
        queue.drain(..end).partition(|(k, _)| *k == Queued::Steer);
    queue.splice(..0, rest);
    steer.into_iter().map(|(_, t)| t).collect()
}

fn wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut w = 0;
    for c in s.chars() {
        if c == '\n' {
            rows.push(String::new());
            w = 0;
            continue;
        }
        let cw = c.width().unwrap_or(0);
        if w + cw > width && w > 0 {
            rows.push(String::new());
            w = 0;
        }
        rows.last_mut().unwrap().push(c);
        w += cw;
    }
    rows
}

fn approval_rows(a: &PendingApproval, width: usize) -> Vec<String> {
    if a.prewrapped {
        return a.lines.clone();
    }
    let width = width.saturating_sub(2).max(1);
    a.lines
        .iter()
        .flat_map(|line| wrap(line, width))
        .map(|line| paint(fg(GRAY), &format!("  {line}")))
        .collect()
}

fn rule(width: usize) -> String {
    paint(fg(FAINT), &"─".repeat(width))
}

/// `left` and `right` on one row, right-aligned when they fit.
fn spread(left: &str, right: &str, width: usize) -> String {
    let gap = width.saturating_sub(visible_width(left) + visible_width(right));
    if right.is_empty() || gap < 2 {
        left.to_string()
    } else {
        format!("{left}{}{right}", " ".repeat(gap))
    }
}

/// Key hints: bright key, gray action.
fn hints(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, a)| format!("{} {}", paint(fg(BRIGHT), k), paint(fg(GRAY), a)))
        .collect::<Vec<_>>()
        .join("     ")
}

/// A label with a moving highlight (a "shimmer").
fn shimmer(label: &str, frame: usize) -> String {
    let n = label.chars().count();
    if n == 0 {
        return String::new();
    }
    let pos = frame % (n + 6);
    label
        .chars()
        .enumerate()
        .map(|(i, c)| {
            let d = (i as isize - pos as isize).unsigned_abs();
            let color = match d {
                0 => BRIGHT,
                1 => MID,
                _ => GRAY,
            };
            paint(fg(color), &c.to_string())
        })
        .collect()
}

/// How a tool call reads in the transcript: a verb and its target. Keyed
/// by name on purpose (as are the kinds, file links and diffs below): it is
/// presentation, and depends on what each built-in tool's summary shows (a
/// path, a command), not on its effects.
fn describe_tool(tool: &str, summary: &str) -> (String, String) {
    let verb = match tool {
        "read_file" => "Read",
        "write_file" => "Wrote",
        "edit_file" | "multi_edit" | "edit_range" => "Edited",
        "apply_patch" => "Patched",
        "bash" => "Ran",
        "grep" => "Searched",
        "glob" => "Found",
        "list_dir" => "Listed",
        "view_image" => "Viewed",
        _ => "",
    };
    if verb.is_empty() {
        return (
            "Called".into(),
            format!("{tool} {}", one_line(summary, 200)),
        );
    }
    (verb.into(), one_line(summary, 400))
}

/// The verb while the call still runs: "Reading", then "Read".
fn running_verb(past: &str) -> &str {
    match past {
        "Read" => "Reading",
        "Wrote" => "Writing",
        "Edited" => "Editing",
        "Patched" => "Patching",
        "Ran" => "Running",
        "Searched" => "Searching",
        "Found" => "Finding",
        "Listed" => "Listing",
        "Viewed" => "Viewing",
        "Called" => "Calling",
        verb => verb,
    }
}

/// A turn's calls in words: "Read 2 files, ran a command". A kind with a
/// call still running reads "running a command".
fn group_text(tools: &[ToolRow]) -> String {
    let mut kinds: Vec<(&str, usize, bool)> = Vec::new();
    for t in tools {
        let running = t.status == Status::Running;
        match kinds.iter_mut().find(|(verb, ..)| *verb == t.verb) {
            Some((_, n, live)) => {
                *n += 1;
                *live |= running;
            }
            None => kinds.push((&t.verb, 1, running)),
        }
    }
    let phrases: Vec<String> = kinds
        .into_iter()
        .map(|(verb, n, running)| {
            let object = match (verb, n) {
                ("Ran", 1) => "a command".into(),
                ("Ran", n) => format!("{n} commands"),
                ("Searched", 1) => "files".into(),
                ("Searched", n) => format!("files {n} times"),
                ("Found", _) => "files".into(),
                ("Listed", 1) => "a folder".into(),
                ("Listed", n) => format!("{n} folders"),
                ("Viewed", 1) => "an image".into(),
                ("Viewed", n) => format!("{n} images"),
                ("Called", 1) => "a tool".into(),
                ("Called", n) => format!("{n} tools"),
                (_, 1) => "a file".into(),
                (_, n) => format!("{n} files"),
            };
            let verb = if running { running_verb(verb) } else { verb };
            format!("{} {object}", verb.to_lowercase())
        })
        .collect();
    let text = phrases.join(", ");
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn tool_kind(tool: &str) -> &'static str {
    match tool {
        "read_file" | "grep" | "glob" | "list_dir" | "view_image" => "read",
        "write_file" | "edit_file" | "multi_edit" | "edit_range" | "apply_patch" => "edit",
        "bash" => "command",
        _ => "tool",
    }
}

/// "+3 / -1" from a unified diff.
fn diff_stat(d: &str) -> String {
    let add = d
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .count();
    let del = d
        .lines()
        .filter(|l| l.starts_with('-') && !l.starts_with("---"))
        .count();
    format!("+{add} / -{del}")
}

/// A tool call's row in the classic look: `lead`, the verb (bright for the
/// turn's only call), the target and the note, no marks or times.
fn classic_tool_row(
    t: &ToolRow,
    lead: &str,
    single: bool,
    live: bool,
    frame: usize,
    w: usize,
    cwd: &str,
) -> String {
    let note = if t.note.is_empty() {
        String::new()
    } else {
        format!(" {}", t.note)
    };
    let verb = match t.status {
        Status::Running => running_verb(&t.verb),
        _ => &t.verb,
    };
    let used = visible_width(lead) + verb.chars().count() + note.chars().count() + 1;
    let mut target = paint(fg(GRAY), &truncate(&t.target, w.saturating_sub(used)));
    if matches!(
        t.tool.as_str(),
        "read_file" | "write_file" | "edit_file" | "multi_edit" | "edit_range"
    ) {
        if let Some(url) = file_url(cwd, &t.target) {
            target = link(&url, &target);
        }
    }
    let verb = match t.status {
        Status::Running if live => shimmer(verb, frame),
        Status::Failed => paint(fg(RED), verb),
        _ if single => paint(fg(BRIGHT), verb),
        _ => paint(fg(GRAY), verb),
    };
    format!("{lead}{verb} {target}{}", paint(fg(GRAY), &note))
}

/// "3 read · 1 edited · 2 commands": a turn's tool calls by kind.
fn tally_text(tally: &[(&str, usize)]) -> String {
    tally
        .iter()
        .map(|(kind, n)| match (*kind, *n) {
            ("read", n) => format!("{n} read"),
            ("edit", n) => format!("{n} edited"),
            ("command", 1) => "1 command".into(),
            ("command", n) => format!("{n} commands"),
            (_, 1) => "1 tool".into(),
            (_, n) => format!("{n} tools"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One collapsed line for a reasoning block.
fn thinking_summary(text: &str, secs: u64, width: usize) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .trim_matches('*');
    let head = if secs > 0 {
        format!("• Thought for {secs}s")
    } else {
        "• Thought".to_string()
    };
    let rest = width.saturating_sub(head.chars().count() + 3);
    if first.is_empty() || rest < 8 {
        head
    } else {
        format!("{head} · {}", truncate(first, rest))
    }
}

impl Screen {
    fn new(footer: Footer, editor: Editor, home: PathBuf) -> Self {
        let (w, h) = terminal::size().unwrap_or((80, 24));
        Screen {
            instance: crate::instance::FIRST,
            out: Out {
                on: true,
                to: crate::record_tape::stdout(),
            },
            missed: 0,
            closing: false,
            request: None,
            instances: None,
            ended: None,
            quit_armed: None,
            close_armed: None,
            width: (w as usize).max(1),
            height: (h as usize).max(1),
            pane_rows: 0,
            cursor_row: 0,
            live: String::new(),
            live_block: Block::None,
            last_block: Block::None,
            md: Markdown::default(),
            fence: None,
            recent: Default::default(),
            window_title: String::new(),
            table: Vec::new(),
            busy: None,
            paused: Duration::ZERO,
            pause_start: None,
            compacting: None,
            tally: Vec::new(),
            turn_tokens: (0, 0),
            thinking_since: None,
            frame: 0,
            editor,
            queue: Vec::new(),
            session: None,
            queue_saved: 0,
            queued: Arc::default(),
            approving: Arc::default(),
            approval: None,
            question: None,
            clear_armed: false,
            modal_gen: 0,
            interrupt_armed: None,
            secret: None,
            tools: Vec::new(),
            menu: None,
            sessions: None,
            picker: None,
            usage: None,
            settings: None,
            modes: None,
            themes: None,
            efforts: None,
            help: None,
            keys: super::keys::current(),
            skills: None,
            tools_menu: None,
            mcp_menu: None,
            log: Default::default(),
            viewer: None,
            review: None,
            deferred: Vec::new(),
            attachments: Vec::new(),
            clipboard_request: false,
            models_request: false,
            files: None,
            file_selected: 0,
            files_closed: false,
            slash_selected: 0,
            slash_moved: false,
            footer,
            cancel: None,
            last_prompt: None,
            hint: None,
            home,
            upgrader: None,
        }
    }

    /// An approval or question is on screen. The input task discards whatever
    /// was already buffered, then accepts a key only if it is read after this.
    fn open_modal(&mut self) {
        self.modal_gen = self.modal_gen.wrapping_add(1);
    }

    // ---------------------------------------------------------- instances

    pub(super) fn set_size(&mut self, w: u16, h: u16) {
        self.width = (w as usize).max(1);
        self.height = (h as usize).max(1);
        self.editor.page = self.height.saturating_sub(4).max(1);
    }

    /// Give the terminal to another conversation's screen.
    pub(super) fn hide(&mut self) {
        self.close_transcript();
        self.instances = None;
        self.clear_pane();
        let _ = self.out.flush();
        self.out.on = false;
        self.missed = 0;
    }

    /// Take the terminal: clear what the other screen left, then draw the
    /// latest rows, all of those printed meanwhile, and the pane.
    pub(super) fn show(&mut self, size: Option<(u16, u16)>) {
        if let Some((w, h)) = size {
            self.set_size(w, h);
        }
        self.out.on = true;
        // What happened here has been seen.
        self.ended = None;
        self.window_title.clear();
        self.sync_window_title();
        if self.waits() {
            // Keys typed so far were meant for the other conversation.
            self.open_modal();
        }
        self.footer.segments = crate::settings::current().statusline;
        let missed = std::mem::take(&mut self.missed);
        let lost = missed.saturating_sub(self.recent.len());
        let title = Some(one_line(&sanitize_text(&self.footer.title), 60))
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "new conversation".into());
        let mut head = format!("── {} · {title} ", self.instance);
        if lost > 0 {
            let key = self.keys.title(KeyAction::ExpandTools);
            head.push_str(&format!("· {lost} earlier rows in the transcript ({key}) "));
        }
        self.repaint(Some(&paint(fg(FAINT), &head)), missed);
    }

    /// Stop everything here: the turn is cancelled, an open approval is
    /// refused and a question is left unanswered.
    pub(super) fn shut(&mut self) {
        self.closing = true;
        if let Some(c) = &self.cancel {
            c.cancel();
        }
        if let Some(a) = self.approval.take() {
            let _ = a.reply.send((Approval::No, None));
        }
        self.question = None;
        self.secret = None;
        self.picker = None;
        // What waits stays saved, for when the session is opened again.
        self.queue.clear();
        self.redraw();
    }

    /// `nyq 2: ` in front of a notification, when there are several.
    fn who(&self) -> String {
        if instances::peers(self.instance).is_empty() {
            String::new()
        } else {
            format!("{}: ", self.instance)
        }
    }

    /// A turn is over; off screen, the list says how until it is shown.
    pub fn turn_ended(&mut self, how: State) {
        self.ended = (!self.out.on).then_some(how);
        self.redraw();
    }

    /// The `/usage` panel.
    pub fn open_usage(&mut self, home: &std::path::Path) {
        self.usage = Some(super::usage_menu::UsageMenu::new(home.to_path_buf()));
        self.redraw();
    }

    pub fn closing(&self) -> bool {
        self.closing
    }

    /// Something here waits for the user's answer.
    fn waits(&self) -> bool {
        self.approval.is_some() || self.question.is_some() || self.secret.is_some()
    }

    fn state(&self) -> State {
        if self.closing {
            State::Closing
        } else if self.approval.is_some() {
            State::Approval
        } else if self.question.is_some() || self.secret.is_some() {
            State::Question
        } else if self.busy.is_some() {
            State::Working
        } else {
            self.ended.unwrap_or(State::Idle)
        }
    }

    /// Quitting ends every conversation. While others work or wait it takes
    /// a second try, so that no turn is lost by mistake.
    pub fn confirm_quit(&mut self) -> bool {
        let busy = instances::peers(self.instance)
            .iter()
            .filter(|r| r.state == State::Working || r.state.waits())
            .count();
        let again = self
            .quit_armed
            .take()
            .is_some_and(|at| at.elapsed() < CONFIRM_WINDOW);
        self.quit_armed = Some(Instant::now());
        if busy == 0 || again {
            return true;
        }
        self.note(&if busy == 1 {
            "Another conversation works or waits for you. Quit again to stop it too; /close closes only this one".to_string()
        } else {
            format!("{busy} other conversations work or wait for you. Quit again to stop them too; /close closes only this one")
        });
        false
    }

    /// Say something about the window. During a turn it is a hint, so that it
    /// does not cut the answer being written in two.
    pub(super) fn note(&mut self, text: &str) {
        if self.is_busy() {
            self.hint = Some(text.to_string());
            self.redraw();
        } else {
            self.print_info(&format!("  {text}."), Style::new());
        }
    }

    /// `/launch`, `/instances` and `/close` act on the window, not on the
    /// conversation: at once, also while a turn runs. False: another command.
    pub fn instance_command(&mut self, line: &str) -> bool {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words[..] {
            ["/launch"] => self.request = Some(Request::Launch),
            ["/instances"] => self.open_instances(),
            ["/close"] => self.close_this(),
            ["/launch", ..] => self.print_error(
                "/launch takes no profile: settings are shared by every conversation of one nyq. Run `nyq --profile NAME` in another terminal instead.",
            ),
            ["/instances" | "/close", ..] => {
                self.print_error(&format!("usage: {} (no arguments)", words[0]))
            }
            _ => return false,
        }
        true
    }

    fn close_this(&mut self) {
        let again = self
            .close_armed
            .take()
            .is_some_and(|at| at.elapsed() < CONFIRM_WINDOW);
        if self.state() == State::Idle || again {
            self.request = Some(Request::Close(self.instance));
            return;
        }
        self.close_armed = Some(Instant::now());
        self.note(&format!(
            "{} works or waits for you. /close again interrupts and closes it",
            self.instance
        ));
    }

    /// Open the instance list. It covers an open approval or question, which
    /// stays unanswered.
    fn open_instances(&mut self) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.usage = None;
        self.instances = Some(InstanceMenu {
            selected: self.instance,
            origin: self.instance,
            filter: None,
            armed: None,
        });
        self.redraw();
    }

    /// Leave the list for the conversation it was opened on.
    fn cancel_instances(&mut self) {
        let origin = self.instances.as_ref().map(|m| m.origin);
        if let Some(id) = origin.filter(|id| *id != self.instance) {
            self.request = Some(Request::Switch(id));
        }
        self.close_instances();
    }

    fn close_instances(&mut self) {
        self.instances = None;
        if self.waits() {
            // The prompt is back: keys typed for the list must not answer it.
            self.open_modal();
        }
        self.redraw();
    }

    fn on_instances_key(&mut self, key: KeyEvent) {
        let Some(m) = &mut self.instances else { return };
        let rows: Vec<_> = m.visible().into_iter().map(|(_, r)| r).collect();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        let armed = m.armed.take();
        let at = rows.iter().position(|r| r.id == m.selected).unwrap_or(0);
        let n = rows.len().max(1);
        let mut go = None;
        match key.code {
            // The list opens with Down and closes with Up, at its top.
            KeyCode::Up if at == 0 => return self.cancel_instances(),
            KeyCode::Up => m.selected = rows.get(at - 1).map_or(m.selected, |r| r.id),
            KeyCode::Down => m.selected = rows.get((at + 1) % n).map_or(m.selected, |r| r.id),
            KeyCode::Enter => go = rows.get(at).map(|r| r.id),
            KeyCode::Esc if m.filter.take().is_some() => {}
            KeyCode::Backspace if m.filter.is_some() => {
                if m.filter.as_mut().and_then(String::pop).is_none() {
                    m.filter = None;
                }
            }
            KeyCode::Char(c) if m.filter.is_some() && text_key(key, c) => {
                m.filter.get_or_insert_default().push(c);
                let found = m.visible();
                if !found.iter().any(|(_, r)| r.id == m.selected) {
                    m.selected = found.first().map_or(m.selected, |(_, r)| r.id);
                }
            }
            KeyCode::Char('/') if key.modifiers.is_empty() => m.filter = Some(String::new()),
            KeyCode::Char(d @ '1'..='9') if key.modifiers.is_empty() => {
                go = rows.get(d as usize - '1' as usize).map(|r| r.id)
            }
            KeyCode::Char('n') if key.modifiers.is_empty() => {
                self.request = Some(Request::Launch);
                return self.close_instances();
            }
            KeyCode::Delete | KeyCode::Backspace if instances::rows().len() > 1 => {
                if armed == Some(m.selected) {
                    self.request = Some(Request::Close(m.selected));
                } else {
                    m.armed = Some(m.selected);
                }
            }
            KeyCode::Esc => return self.cancel_instances(),
            KeyCode::Char('c') if ctrl => return self.cancel_instances(),
            _ => {}
        }
        if matches!(key.code, KeyCode::Up | KeyCode::Down) && m.selected != self.instance {
            self.request = Some(Request::Preview(m.selected, m.clone()));
        }
        if let Some(id) = go {
            if id != self.instance {
                self.request = Some(Request::Switch(id));
            }
            return self.close_instances();
        }
        self.redraw();
    }

    /// Whether another menu or the viewer has the keys.
    fn menu_open(&self) -> bool {
        self.menu.is_some()
            || self.sessions.is_some()
            || self.picker.is_some()
            || self.usage.is_some()
            || self.settings.is_some()
            || self.modes.is_some()
            || self.themes.is_some()
            || self.efforts.is_some()
            || self.help.is_some()
            || self.skills.is_some()
            || self.tools_menu.is_some()
            || self.mcp_menu.is_some()
            || self.viewer.is_some()
    }

    // ------------------------------------------------------------ drawing

    fn clear_pane(&mut self) {
        if self.cursor_row > 0 {
            let _ = queue!(self.out, cursor::MoveUp(self.cursor_row as u16));
        }
        let _ = queue!(
            self.out,
            cursor::MoveToColumn(0),
            terminal::Clear(terminal::ClearType::FromCursorDown)
        );
        self.pane_rows = 0;
        self.cursor_row = 0;
    }

    fn tool_rows(&self, rows: &mut Vec<String>, live: bool) {
        let w = self.width;
        let n = self.tools.len();
        if n == 0 {
            return;
        }
        let mark = |status: Status| {
            let m = match status {
                Status::Running => Mark::Running,
                Status::Ok => Mark::Ok,
                Status::Failed => Mark::Failed,
            };
            chrome::mark(m, self.frame)
        };
        // Durations under a tenth of a second are noise.
        let took = |d: Option<Duration>| {
            d.filter(|d| *d >= Duration::from_millis(100))
                .map(|d| paint(fg(FAINT), &format!("  {}", chrome::elapsed(d))))
                .unwrap_or_default()
        };
        let fancy = chrome::fancy();
        // `single`: the turn's only call, whose verb stands out in the classic look.
        let row_text = |t: &ToolRow, lead: &str, single: bool| {
            if !fancy {
                return classic_tool_row(t, lead, single, live, self.frame, w, &self.footer.cwd);
            }
            let verb = match t.status {
                Status::Running if live => shimmer(&t.verb, self.frame),
                Status::Failed => paint(fg(RED), &t.verb),
                _ => paint(fg(BRIGHT), &t.verb),
            };
            let note = if t.note.is_empty() {
                String::new()
            } else {
                format!(" {}", chrome::note(&t.note))
            };
            let used = visible_width(lead) + 3 + t.verb.chars().count() + visible_width(&note);
            // The time goes before the target has to be cut.
            let took = Some(took(t.took))
                .filter(|took| used + visible_width(took) + visible_width(&t.target) <= w)
                .unwrap_or_default();
            let used = used + visible_width(&took);
            let target = truncate(&t.target, w.saturating_sub(used));
            let mut target = paint(fg(GRAY), &target);
            if matches!(
                t.tool.as_str(),
                "read_file" | "write_file" | "edit_file" | "multi_edit" | "edit_range"
            ) {
                if let Some(url) = file_url(&self.footer.cwd, &t.target) {
                    target = link(&url, &target);
                }
            }
            format!("{lead}{} {verb} {target}{note}{took}", mark(t.status))
        };
        let detail = |t: &ToolRow, rows: &mut Vec<String>, bar: &str| {
            let style = if t.status == Status::Failed {
                fg(RED)
            } else {
                fg(FAINT)
            };
            for d in &t.detail {
                rows.push(format!(
                    "{}{}",
                    paint(fg(FAINT), bar),
                    paint(style, &truncate(d, w.saturating_sub(4)))
                ));
            }
            if let Some(d) = &t.diff {
                let bar = paint(fg(FAINT), bar);
                let mut shown = numbered_diff(d, true, w, &bar);
                if shown.len() > INLINE_DIFF_ROWS {
                    let more = shown.len() - INLINE_DIFF_ROWS;
                    shown.truncate(INLINE_DIFF_ROWS);
                    let view = self
                        .keys
                        .hint(KeyAction::ExpandTools)
                        .unwrap_or_else(|| "/transcript".into());
                    shown.push(format!(
                        "{bar}{}",
                        paint(fg(FAINT), &format!("… {more} more lines ({view} to view)"))
                    ));
                }
                rows.extend(shown);
            }
        };
        if n == 1 {
            let t = &self.tools[0];
            let lead = if fancy {
                String::new()
            } else {
                format!("{} ", paint(fg(BRIGHT), "●"))
            };
            rows.push(row_text(t, &lead, true));
            detail(t, rows, "  │ ");
            return;
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for t in &self.tools {
            let k = tool_kind(&t.tool);
            match counts.iter_mut().find(|(c, _)| *c == k) {
                Some((_, n)) => *n += 1,
                None => counts.push((k, 1)),
            }
        }
        let parts: Vec<String> = counts
            .iter()
            .map(|(k, c)| match (*k, *c) {
                ("edit", 1) => "1 edit".into(),
                ("edit", c) => format!("{c} edits"),
                ("command", 1) => "1 command".into(),
                ("command", c) => format!("{c} commands"),
                ("tool", 1) => "1 tool".into(),
                ("tool", c) => format!("{c} tools"),
                (k, c) => format!("{c} {k}"),
            })
            .collect();
        // The group's mark: running while any call runs, else failed if any failed.
        let status = [Status::Running, Status::Failed]
            .into_iter()
            .find(|s| self.tools.iter().any(|t| t.status == *s))
            .unwrap_or(Status::Ok);
        let total = self.tools.iter().filter_map(|t| t.took).sum::<Duration>();
        if !fancy {
            rows.push(format!(
                "{} {}",
                paint(fg(BRIGHT), "●"),
                paint(
                    fg(GRAY),
                    &truncate(&group_text(&self.tools), w.saturating_sub(2))
                )
            ));
        } else {
            rows.push(format!(
                "{} {}{}{}",
                mark(status),
                paint(fg(BRIGHT), &format!("{n} tool calls")),
                paint(fg(GRAY), &format!(" · {}", parts.join(" · "))),
                took((status != Status::Running).then_some(total))
            ));
        }
        if !live && crate::settings::current().collapse_tool_calls {
            return;
        }
        for (i, t) in self.tools.iter().enumerate() {
            let last = i + 1 == n;
            rows.push(row_text(
                t,
                &paint(
                    fg(if fancy { FAINT } else { GRAY }),
                    if last { "└ " } else { "├ " },
                ),
                false,
            ));
            detail(t, rows, if last { "  │ " } else { "│ │ " });
        }
    }

    fn pane(&self) -> (Vec<String>, usize, usize) {
        let w = self.width;
        let mut rows = Vec::new();
        match self.live_block {
            Block::Reasoning => {}
            _ if !self.live.is_empty() || !self.table.is_empty() => {
                // A table still streaming shows laid out at the current width.
                match self.table.len() {
                    0 => {}
                    1 => rows.extend(
                        wrap(&self.table[0], w.saturating_sub(2))
                            .into_iter()
                            .map(|r| format!("  {r}")),
                    ),
                    _ => rows.extend(self.table_rows(&self.table)),
                }
                for r in wrap(&self.live, w.saturating_sub(2))
                    .into_iter()
                    .filter(|_| !self.live.is_empty())
                {
                    rows.push(format!("  {r}"));
                }
            }
            _ => {}
        }
        self.tool_rows(&mut rows, true);
        // One compact line per running subagent.
        for line in crate::subagents::live_lines(self.instance) {
            let text = truncate(&sanitize_text(&line), w.saturating_sub(5).max(1));
            rows.push(format!(
                "  {} {}",
                paint(fg(FAINT), "↳"),
                paint(fg(GRAY), &text)
            ));
        }

        // The tail of a running command's output.
        let shell = self.busy.as_ref().is_some_and(|(l, _)| l == "Running");
        if shell
            || self
                .tools
                .iter()
                .any(|t| t.status == Status::Running && t.tool == "bash")
        {
            for line in crate::tools::live_tail(self.instance, LIVE_OUTPUT_ROWS) {
                let text = truncate(&sanitize_text(&line), w.saturating_sub(4).max(1));
                rows.push(format!(
                    "{}{}",
                    paint(fg(FAINT), "  │ "),
                    paint(fg(FAINT), &text)
                ));
            }
        }

        let fancy = chrome::fancy();
        // Status: what the agent is doing.
        if let Some((label, start)) = &self.busy.as_ref().filter(|_| !fancy) {
            if !rows.is_empty() {
                rows.push(String::new());
            }
            rows.push(self.classic_working_line(label, *start));
        } else if let Some((label, start)) = &self.busy {
            let mut facts = vec![chrome::clock(self.working_time(*start).as_secs())];
            let progress = self.compaction_progress();
            if let Some((_, took)) = &progress {
                facts = vec![took.clone()];
            }
            let label = progress.as_ref().map_or(label, |(label, _)| label);
            if progress.is_some() {
                // The turn's own numbers stand still.
            } else if self.turn_tokens != (0, 0) {
                facts.push(format!(
                    "↑{} ↓{}",
                    tokens(self.turn_tokens.0),
                    tokens(self.turn_tokens.1)
                ));
            }
            if progress.is_none() && !self.tally.is_empty() {
                facts.push(tally_text(&self.tally));
            }
            let detail = if self.live_block == Block::Reasoning {
                self.live
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim()
            } else {
                ""
            };
            let label = shimmer(&truncate(label, w.saturating_sub(24).max(8)), self.frame);
            let interrupt = self.keys.hint(KeyAction::Interrupt);
            if !rows.is_empty() {
                rows.push(String::new());
            }
            rows.push(chrome::working_line(
                &label,
                &facts,
                detail,
                interrupt.as_deref(),
                self.frame,
                w,
            ));
        }
        if let Some(h) = &self.hint {
            rows.extend(wrap(h, w).iter().map(|l| paint(fg(YELLOW), l)));
        }
        // With several conversations open: which one this is, and who waits.
        let key = self.keys.hint(KeyAction::Instances);
        if let Some((line, waits)) = instances::summary(
            instances::peers(self.instance),
            self.instance,
            key.as_deref(),
        ) {
            let color = if waits { YELLOW } else { FAINT };
            rows.push(paint(fg(color), &truncate(&line, w)));
        }
        for (kind, text) in &self.queue {
            let tag = match kind {
                Queued::Steer => " (steer)",
                Queued::NextTurn => " (next)",
                Queued::FollowUp => " (follow-up)",
            };
            let text = truncate(&one_line(text, w), w.saturating_sub(tag.len() + 3));
            rows.push(format!(
                "{} {}{}",
                paint(fg(FAINT), if fancy { "›" } else { "┃" }),
                paint(fg(GRAY), &text),
                paint(fg(FAINT), tag)
            ));
        }
        // A blank row separates the input from what is above it (always, in
        // the fancy look).
        if fancy || !rows.is_empty() {
            rows.push(String::new());
        }

        // Input, or the approval prompt in its place.
        let (mut cursor_row, mut cursor_col);
        // The instance list covers a prompt; it is still there underneath.
        let listing = self.instances.is_some();
        if let Some(a) = self.approval.as_ref().filter(|_| !listing) {
            if let Some(origin) = &a.origin {
                rows.push(format!(
                    "{} {}",
                    paint(fg(YELLOW), "┃"),
                    paint(fg(GRAY), &truncate(origin, w.saturating_sub(3)))
                ));
            }
            rows.push(format!("{} {}", paint(fg(YELLOW), "┃"), a.title));
            cursor_row = rows.len() - 1;
            cursor_col = 2;
            rows.push(rule(w));
            rows.push(paint(fg(BRIGHT).bold(), "Approve"));
            rows.push(String::new());
            let shown = approval_rows(a, w);
            let max_scroll = shown.len().saturating_sub(MAX_PREVIEW);
            let scroll = a.scroll.min(max_scroll);
            let more = shown.len().saturating_sub(scroll + MAX_PREVIEW);
            rows.extend(shown.into_iter().skip(scroll).take(MAX_PREVIEW));
            if scroll > 0 || more > 0 {
                rows.push(paint(
                    fg(GRAY),
                    &format!("  … {scroll} above, {more} below"),
                ));
            }
            if !a.lines.is_empty() {
                rows.push(String::new());
            }
            for (i, (key, _, text)) in approval_choices(a).iter().enumerate() {
                let sel = Some(i) == a.selected;
                let label = truncate(&format!("{}. {text}", i + 1), w.saturating_sub(6));
                rows.push(format!(
                    "{}{}  {}",
                    if sel {
                        paint(fg(BRIGHT), "› ")
                    } else {
                        "  ".into()
                    },
                    paint(fg(if sel { BRIGHT } else { GRAY }), &key.to_string()),
                    if sel {
                        paint(fg(BRIGHT).bold(), &label)
                    } else {
                        paint(fg(MID), &label)
                    }
                ));
            }
            if a.noting || !a.note.is_empty() {
                // Show the end of a long note, where the cursor is.
                let room = w.saturating_sub(8).max(1);
                let shown: String = {
                    let chars: Vec<char> = a.note.chars().collect();
                    chars[chars.len().saturating_sub(room)..].iter().collect()
                };
                if a.noting {
                    cursor_row = rows.len();
                    cursor_col = 6 + visible_width(&shown);
                }
                rows.push(format!(
                    "{} {}",
                    paint(fg(YELLOW), "note"),
                    paint(fg(MID), &shown)
                ));
            }
            rows.push(rule(w));
            let keys = if a.noting {
                vec![("Enter", "Done"), ("Esc", "Clear note")]
            } else {
                let mut keys = vec![("↑↓", "Select"), ("Enter", "Confirm"), ("Tab", "Note")];
                if scroll > 0 || more > 0 {
                    keys.push(("PgUp/PgDn", "Scroll"));
                }
                if a.review.is_some() {
                    keys.push(("v", "Review"));
                }
                keys.push(("Esc", "Interrupt"));
                keys
            };
            rows.push(hints(&keys));
        } else if let Some(sec) = self.secret.as_ref().filter(|_| !listing) {
            for l in wrap(&sanitize_text(&sec.prompt), w.saturating_sub(2).max(1)) {
                rows.push(paint(fg(BRIGHT).bold(), &l));
            }
            let value = if sec.masked {
                "•".repeat(sec.text.chars().count().min(w.saturating_sub(3)))
            } else {
                // Keep the end visible while typing a long endpoint URL.
                let text = sanitize_text(&sec.text);
                let mut tail = String::new();
                for ch in text.chars().rev() {
                    if visible_width(&tail) + visible_width(&ch.to_string()) > w.saturating_sub(3) {
                        break;
                    }
                    tail.insert(0, ch);
                }
                tail
            };
            cursor_row = rows.len();
            cursor_col = 2 + visible_width(&value);
            rows.push(format!("{} {value}", paint(fg(BRIGHT), "┃")));
            rows.push(rule(w));
            rows.push(hints(&[("Enter", "Save"), ("Esc", "Cancel")]));
        } else if !fancy {
            let view = self.editor.render(w.saturating_sub(2).max(1));
            let top = rows.len();
            for l in &view.lines {
                rows.push(format!("{} {l}", paint(fg(BRIGHT), "┃")));
            }
            cursor_row = top + view.cursor_row;
            cursor_col = 2 + view.cursor_col;
            self.below_input(&mut rows, w);
        } else {
            let view = self.editor.render(chrome::input_width(w));
            let busy = self.busy.is_some();
            let placeholder = self
                .editor
                .is_empty()
                .then(|| chrome::placeholder(busy, &self.keys));
            let (framed, text_row, text_col) =
                chrome::input_box(&view.lines, placeholder.as_deref(), w, busy);
            let top = rows.len();
            rows.extend(framed);
            cursor_row = top + text_row + view.cursor_row;
            cursor_col = text_col + view.cursor_col;
            self.below_input(&mut rows, w);
        }

        // Keep the pane on screen: drop rows above the cursor first.
        let max = self.height.max(1);
        let excess = rows.len().saturating_sub(max);
        let dropped = excess.min(cursor_row);
        rows.drain(..dropped);
        rows.truncate(max);
        for row in &mut rows {
            if visible_width(row) > w {
                *row = clip_width(row, w);
            }
        }
        (rows, cursor_row - dropped, cursor_col)
    }

    /// Under the input: an open question, a menu, or the status line.
    fn below_input(&self, rows: &mut Vec<String>, w: usize) {
        if let Some(q) = self.question.as_ref().filter(|_| self.instances.is_none()) {
            rows.push(rule(w));
            rows.push(paint(
                fg(BRIGHT).bold(),
                q.menu.as_deref().unwrap_or("Question"),
            ));
            let question = sanitize_text(&q.question);
            for l in wrap(&question, w.saturating_sub(2).max(1)) {
                rows.push(paint(fg(MID), &l));
            }
            rows.push(String::new());
            for (i, o) in q.options.iter().enumerate() {
                let sel = i == q.selected;
                let lead = if sel {
                    paint(fg(BRIGHT), "› ")
                } else {
                    "  ".into()
                };
                let text = one_line(&format!("{}. {o}", i + 1), w.saturating_sub(2).max(1));
                rows.push(format!(
                    "{lead}{}",
                    if sel {
                        paint(fg(BRIGHT).bold(), &text)
                    } else {
                        paint(fg(MID), &text)
                    }
                ));
            }
            rows.push(rule(w));
            rows.push(if self.clear_armed {
                hints(&[("Esc", "again clears your answer")])
            } else if q.menu.is_some() {
                hints(&[("↑↓", "Navigate"), ("Enter", "Choose"), ("Esc", "Close")])
            } else {
                hints(&[
                    ("↑↓", "Navigate"),
                    ("Enter", "Choose"),
                    ("type", "Own answer"),
                    ("Esc", "Skip"),
                ])
            });
        } else if !chrome::fancy() {
            if !self.menu_rows(rows) {
                rows.push(String::new());
                rows.push(self.footer_line());
            }
        } else {
            let at = rows.len();
            if !self.menu_rows(rows) {
                rows.push(self.footer_line());
            } else if chrome::boxed(w)
                && rows
                    .get(at)
                    .is_some_and(|r| super::render::strip_ansi(r).chars().all(|c| c == '─'))
            {
                // The box already closes the input: no rule above the menu.
                rows.remove(at);
            }
        }
    }

    /// The classic working line: `• Working (12s · ↑1k ↓20 · esc twice to interrupt)`.
    fn classic_working_line(&self, label: &str, start: Instant) -> String {
        let w = self.width;
        let mut parts = vec![format!("{}s", self.working_time(start).as_secs())];
        let progress = self.compaction_progress();
        if let Some((_, took)) = &progress {
            parts = vec![took.clone()];
        }
        let label = progress.as_ref().map_or(label, |(label, _)| label);
        if progress.is_some() {
            // The turn's own numbers stand still.
        } else if self.turn_tokens != (0, 0) {
            parts.push(format!(
                "↑{} ↓{}",
                tokens(self.turn_tokens.0),
                tokens(self.turn_tokens.1)
            ));
        }
        if progress.is_none() && !self.tally.is_empty() {
            parts.push(tally_text(&self.tally));
        }
        if let Some(key) = self.keys.hint(KeyAction::Interrupt) {
            parts.push(format!("{key} twice to interrupt"));
        }
        let suffix = format!(" ({})", parts.join(" · "));
        let label = truncate(label, w.saturating_sub(suffix.chars().count() + 4).max(1));
        let detail = if self.live_block == Block::Reasoning {
            let last = self
                .live
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            truncate(
                last,
                w.saturating_sub(label.chars().count() + suffix.chars().count() + 4),
            )
        } else {
            String::new()
        };
        let mut line = format!("{} {}", paint(fg(BRIGHT), "•"), shimmer(&label, self.frame));
        line.push_str(&paint(fg(GRAY), &suffix));
        if !detail.is_empty() {
            line.push_str(&paint(fg(FAINT).italic(), &format!(" {detail}")));
        }
        line
    }

    fn footer_line(&self) -> String {
        if chrome::fancy() {
            chrome::status_line(&self.footer, self.width, &self.upgrade_label())
        } else {
            self.classic_footer_line()
        }
    }

    /// The classic status line: `mode · model` on the left, with the effort
    /// when it was changed and ⚡ in fast mode, the segments in one faint run
    /// on the right.
    fn classic_footer_line(&self) -> String {
        let f = &self.footer;
        let left = super::statusline::classic_left(f)
            .into_iter()
            .enumerate()
            .map(|(i, part)| paint(fg(if i == 0 { MID } else { GRAY }), &sanitize_text(&part)))
            .collect::<Vec<_>>()
            .join(&paint(fg(GRAY), " · "));
        if visible_width(&left) > self.width {
            return clip_width(&left, self.width);
        }
        let right: Vec<String> = super::statusline::segments(f, self.width)
            .into_iter()
            .filter(|(kind, _)| *kind != super::statusline::Kind::Mode)
            .map(|(_, s)| s)
            .collect();
        let right = right.join(" · ");
        let mut room = self.width.saturating_sub(visible_width(&left) + 4);
        let upgrade = self.upgrade_label();
        let upgrade = if upgrade.is_empty() {
            String::new()
        } else {
            let label = truncate(&upgrade, room);
            room = room.saturating_sub(label.chars().count() + 3);
            let color = if label.starts_with("upgrading") {
                GRAY
            } else {
                YELLOW
            };
            let sep = if right.is_empty() || room == 0 {
                ""
            } else {
                " · "
            };
            format!("{}{}", paint(fg(color), &label), paint(fg(FAINT), sep))
        };
        let right = format!(
            "{upgrade}{}",
            paint(fg(FAINT), &truncate(&sanitize_text(&right), room))
        );
        if left.is_empty() {
            return right;
        }
        spread(&left, &right, self.width)
    }

    /// The auto-upgrade status for the status line (empty: nothing to show).
    fn upgrade_label(&self) -> String {
        match &self.upgrader {
            Some(u) if crate::auto_upgrade::enabled(crate::settings::current().auto_upgrade) => {
                u.status_label()
            }
            _ => String::new(),
        }
    }

    /// What Ctrl+G must know about the screen to decide whether to relaunch.
    pub fn upgrade_facts(&self) -> crate::auto_upgrade::ApplyFacts {
        let enabled = self.upgrader.is_some()
            && crate::auto_upgrade::enabled(crate::settings::current().auto_upgrade);
        crate::auto_upgrade::ApplyFacts {
            busy: self.is_busy(),
            queued: !self.queue.is_empty(),
            question: self.question.is_some(),
            approval: self.approval.is_some(),
            secret: self.secret.is_some(),
            session_picker: self.sessions.is_some(),
            menu: self.menu.is_some()
                || self.picker.is_some()
                || self.usage.is_some()
                || self.settings.is_some()
                || self.modes.is_some()
                || self.themes.is_some()
                || self.efforts.is_some()
                || self.skills.is_some()
                || self.tools_menu.is_some()
                || self.mcp_menu.is_some()
                || self.instances.is_some(),
            instances: !instances::peers(self.instance).is_empty(),
            transcript: self.viewer.is_some(),
            draft: !self.editor.is_empty(),
            attachments: !self.attachments.is_empty(),
            enabled,
            state: self.upgrader.as_ref().map(|u| u.state()),
        }
    }

    /// Replace the one-off hint in the status area.
    pub fn set_hint(&mut self, hint: Option<String>) {
        self.hint = hint;
        self.redraw();
    }

    /// Ctrl+G: ask the app loop to relaunch, or say why it can't now.
    fn request_upgrade(&mut self, commands: &mpsc::UnboundedSender<Command>) {
        match crate::auto_upgrade::apply_refusal(&self.upgrade_facts()) {
            Some(notice) => self.hint = Some(notice.to_string()),
            None => {
                self.hint = Some("Reloading nyq…".into());
                let _ = commands.send(Command::ApplyUpgrade);
            }
        }
        self.redraw();
    }

    /// The slash-command or model menu under the input. Returns false if none.
    fn menu_rows(&self, rows: &mut Vec<String>) -> bool {
        let w = self.width;
        // These two draw themselves (list, preview, notes and hints).
        if let Some(m) = &self.skills {
            rows.extend(m.render(w, self.height));
            return true;
        }
        if let Some(m) = &self.tools_menu {
            rows.extend(m.render(w, self.height));
            return true;
        }
        if let Some(m) = &self.mcp_menu {
            rows.extend(m.render(w, self.height));
            return true;
        }
        let mut shown_rows = MENU_ROWS;
        // The characters of each label that match what was typed.
        let mut marks: Vec<Vec<usize>> = Vec::new();
        let (header, items, selected, keys): (String, Vec<MenuItem>, usize, Vec<(&str, &str)>) =
            if let Some(m) = &self.instances {
                let open = m.visible();
                let items = open
                    .iter()
                    .map(|(i, r)| MenuItem {
                        label: format!(
                            "{}  {}",
                            i + 1,
                            Some(one_line(&sanitize_text(&r.title), 60))
                                .filter(|t| !t.trim().is_empty())
                                .unwrap_or_else(|| "new conversation".into())
                        ),
                        detail: if m.armed == Some(r.id) {
                            "Delete again closes it".into()
                        } else if r.model.trim().is_empty() {
                            r.status()
                        } else {
                            format!(
                                "{} · {}",
                                r.status(),
                                one_line(&sanitize_text(&r.model), 40)
                            )
                        },
                        tag: if r.id == self.instance {
                            format!("{} · on screen", r.id)
                        } else {
                            r.id.to_string()
                        },
                    })
                    .collect();
                let mut keys = vec![("↑↓", "Navigate"), ("Enter", "Switch")];
                if m.filter.is_none() {
                    keys.extend([("n", "New"), ("/", "Search")]);
                }
                if instances::rows().len() > 1 {
                    keys.push(("Del", "Close"));
                }
                keys.push(("Esc", "Back"));
                let prefix = format!(
                    "{} {}  ",
                    paint(fg(BRIGHT).bold(), "Instances"),
                    paint(fg(GRAY), &open.len().to_string())
                );
                let filter = match &m.filter {
                    Some(f) => format!("/{f}"),
                    None => String::new(),
                };
                (
                    fit_header(prefix, &filter, false, w),
                    items,
                    open.iter()
                        .position(|(_, r)| r.id == m.selected)
                        .unwrap_or(0),
                    keys,
                )
            } else if let Some(s) = self.menu.as_ref().and_then(|m| m.steps.as_ref()) {
                let model = sanitize_text(&s.choice.model);
                let header = format!("{}  ", paint(fg(BRIGHT).bold(), s.title()));
                let row = |(label, detail): (&str, &str)| MenuItem {
                    label: label.to_string(),
                    detail: detail.to_string(),
                    tag: String::new(),
                };
                (
                    fit_header(header, &model, true, w),
                    s.rows().into_iter().map(row).collect(),
                    s.selected,
                    vec![("↑↓", "Navigate"), ("Enter", "Use"), ("Esc", "Back")],
                )
            } else if let Some(m) = &self.menu {
                let visible = m.visible();
                let tabs: Vec<String> = m
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        if i == m.tab {
                            paint(fg(BRIGHT), &format!("[{t}]"))
                        } else {
                            paint(fg(GRAY), t)
                        }
                    })
                    .collect();
                let prefix = format!(
                    "{} {}  {}  ",
                    paint(fg(BRIGHT).bold(), "Models"),
                    paint(fg(GRAY), &visible.len().to_string()),
                    tabs.join(" ")
                );
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    m.filter.as_str()
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let current = (self.footer.provider.as_str(), self.footer.model.as_str());
                let items = visible
                    .iter()
                    .map(|c| MenuItem {
                        label: sanitize_text(&c.model),
                        detail: [
                            if (c.provider.as_str(), c.model.as_str()) == current {
                                "current".to_string()
                            } else {
                                String::new()
                            },
                            c.context_window
                                .map(|n| format!("{} ctx", tokens(n)))
                                .unwrap_or_default(),
                            if c.efforts.is_empty() {
                                String::new()
                            } else {
                                format!("effort {}", c.efforts.join("/"))
                            },
                            super::model_steps::speed_label(c),
                            c.price.clone().unwrap_or_default(),
                        ]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · "),
                        tag: c.provider.clone(),
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![
                        ("↑↓", "Navigate"),
                        ("Tab", "Provider"),
                        ("Enter", "Use"),
                        ("Esc", "Close"),
                    ],
                )
            } else if let Some(m) = &self.settings {
                let s = crate::settings::current();
                let live = self.live();
                let items = m.items(&s, &live);
                let tabs: Vec<String> = crate::settings::Category::ALL
                    .iter()
                    .map(|c| {
                        if *c == m.category {
                            paint(fg(BRIGHT), &format!("[{}]", c.label()))
                        } else {
                            paint(fg(GRAY), c.label())
                        }
                    })
                    .collect();
                let prefix = format!(
                    "{} {}  {}  ",
                    paint(fg(BRIGHT).bold(), "Settings"),
                    paint(fg(GRAY), &items.len().to_string()),
                    tabs.join(" ")
                );
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    m.filter.as_str()
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let items = items
                    .iter()
                    .map(|spec| MenuItem {
                        label: spec.label.to_string(),
                        detail: sanitize_text(&match crate::settings::source(spec.id) {
                            Some(layer) => format!(
                                "{} · {}",
                                crate::settings::value(spec.id, &s, &live),
                                layer.label()
                            ),
                            None => crate::settings::value(spec.id, &s, &live),
                        }),
                        tag: spec.description.to_string(),
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![
                        ("↑↓", "Navigate"),
                        ("Tab", "Category"),
                        ("Enter", "Change"),
                        ("Esc", "Close"),
                    ],
                )
            } else if let Some(m) = &self.efforts {
                let visible = m.rows();
                let prefix = format!("{}  ", paint(fg(BRIGHT).bold(), "Thinking level"));
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    &m.filter
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let current = self.footer.effort.as_deref().unwrap_or("auto");
                let items = visible
                    .iter()
                    .map(|level| MenuItem {
                        label: (*level).to_string(),
                        detail: if *level == "auto" {
                            "Model default".into()
                        } else {
                            String::new()
                        },
                        tag: if *level == current {
                            "current".into()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![("↑↓", "Navigate"), ("Enter", "Use"), ("Esc", "Close")],
                )
            } else if let Some(m) = &self.themes {
                let prefix = format!("{}  ", paint(fg(BRIGHT).bold(), "Theme"));
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    &m.filter
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let current = crate::settings::current().theme;
                let items = m
                    .rows()
                    .into_iter()
                    .map(|name| MenuItem {
                        label: name.to_string(),
                        detail: match name {
                            "auto" => "Follow the terminal background",
                            "dark" | "light" => "nyq's own colors",
                            _ => "",
                        }
                        .into(),
                        tag: if name == current {
                            "current".into()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![("↑↓", "Preview"), ("Enter", "Save"), ("Esc", "Go back")],
                )
            } else if let Some(m) = &self.modes {
                let visible = m.rows();
                let prefix = format!(
                    "{} {}  ",
                    paint(fg(BRIGHT).bold(), "Permissions"),
                    paint(fg(GRAY), &visible.len().to_string())
                );
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    m.filter.as_str()
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let current = self.footer.permission_mode.as_str();
                let items = visible
                    .iter()
                    .map(|row| MenuItem {
                        label: row.label.to_string(),
                        detail: row.detail.to_string(),
                        tag: if row.id == current {
                            "current".into()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![("↑↓", "Navigate"), ("Enter", "Use"), ("Esc", "Close")],
                )
            } else if let Some(m) = &self.help {
                let visible = m.rows();
                let tabs: Vec<String> = std::iter::once(None)
                    .chain(crate::slash::Category::ALL.iter().copied().map(Some))
                    .map(|c| {
                        let label = c.map_or("All", |c| c.label());
                        if c == m.category {
                            paint(fg(BRIGHT), &format!("[{label}]"))
                        } else {
                            paint(fg(GRAY), label)
                        }
                    })
                    .collect();
                let prefix = format!(
                    "{} {}  {}  ",
                    paint(fg(BRIGHT).bold(), "Help"),
                    paint(fg(GRAY), &visible.len().to_string()),
                    tabs.join(" ")
                );
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    m.filter.as_str()
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let items = visible
                    .iter()
                    .map(|e| MenuItem {
                        label: e.command.clone(),
                        detail: sanitize_text(&e.description),
                        tag: e.category.label().to_string(),
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![
                        ("↑↓", "Navigate"),
                        ("Tab", "Category"),
                        ("Enter", "Run"),
                        ("Esc", "Close"),
                    ],
                )
            } else if let Some(m) = &self.sessions {
                let visible = m.visible();
                let scope = |label: &str, on: bool| {
                    if on {
                        paint(fg(BRIGHT), &format!("[{label}]"))
                    } else {
                        paint(fg(GRAY), label)
                    }
                };
                let prefix = format!(
                    "{} {}  {} {}  ",
                    paint(fg(BRIGHT).bold(), "Sessions"),
                    paint(fg(GRAY), &visible.len().to_string()),
                    scope("This workspace", !m.all),
                    scope("All workspaces", m.all)
                );
                let filter_text = if m.filter.is_empty() {
                    "Type to filter"
                } else {
                    m.filter.as_str()
                };
                let header = fit_header(prefix, filter_text, m.filter.is_empty(), w);
                let now = chrono::Utc::now();
                let items = visible
                    .iter()
                    .map(|m| MenuItem {
                        label: one_line(&m.title, 200),
                        detail: one_line(&tilde(&m.cwd.display().to_string()), 200),
                        tag: format!(
                            "{} turn{} · {}",
                            m.turns,
                            if m.turns == 1 { "" } else { "s" },
                            ago(m.updated, now)
                        ),
                    })
                    .collect();
                (
                    header,
                    items,
                    m.selected,
                    vec![
                        ("↑↓", "Navigate"),
                        ("Tab", "Scope"),
                        ("Enter", "Resume"),
                        ("Esc", "Close"),
                    ],
                )
            } else if let Some(m) = &self.usage {
                shown_rows = 10;
                let tabs: Vec<String> = m
                    .tabs()
                    .map(|(name, on)| {
                        if on {
                            paint(fg(BRIGHT), &format!("[{name}]"))
                        } else {
                            paint(fg(GRAY), name)
                        }
                    })
                    .collect();
                let title = one_line(&sanitize_text(&m.title()), 40);
                let prefix = format!("{}  {}  ", paint(fg(BRIGHT).bold(), &title), tabs.join(" "));
                let filter = &m.list.filter;
                let hint = if m.detailed() {
                    ""
                } else if filter.is_empty() {
                    "Type to filter"
                } else {
                    filter
                };
                let items = m
                    .rows()
                    .into_iter()
                    .map(|c| MenuItem {
                        label: one_line(&sanitize_text(&c.label), 200),
                        detail: String::new(),
                        tag: c.tag,
                    })
                    .collect();
                let (enter, esc) = if m.detailed() {
                    // Rows of figures: nothing to select.
                    ("Back", "Back")
                } else {
                    ("Details", "Close")
                };
                (
                    fit_header(prefix, hint, filter.is_empty(), w),
                    items,
                    if m.detailed() { 0 } else { m.list.selected },
                    vec![
                        ("←→", "Period"),
                        ("Enter", enter),
                        ("Ctrl+R", "Refresh"),
                        ("Esc", esc),
                    ],
                )
            } else if let Some(p) = &self.picker {
                let visible = p.visible();
                let prefix = format!(
                    "{} {}  ",
                    paint(fg(BRIGHT).bold(), &p.title),
                    paint(fg(GRAY), &visible.len().to_string())
                );
                let filter = &p.list.filter;
                let filter_text = if filter.is_empty() {
                    "Type to filter"
                } else {
                    filter
                };
                let items = visible
                    .iter()
                    .map(|(_, c)| MenuItem {
                        label: one_line(&c.label, 200),
                        detail: String::new(),
                        tag: one_line(&c.tag, 40),
                    })
                    .collect();
                (
                    fit_header(prefix, filter_text, filter.is_empty(), w),
                    items,
                    p.list.selected,
                    vec![("↑↓", "Navigate"), ("Enter", p.action), ("Esc", "Cancel")],
                )
            } else if let Some(found) = self.file_matches().filter(|_| self.approval.is_none()) {
                let header = format!(
                    "{} {}",
                    paint(fg(BRIGHT).bold(), "Files"),
                    paint(fg(GRAY), &found.len().to_string())
                );
                let folder = found
                    .get(self.file_selected.min(found.len() - 1))
                    .is_some_and(super::files::Hit::is_folder);
                if self.height >= 24 {
                    shown_rows = 10;
                }
                let items = found
                    .into_iter()
                    .map(|f| {
                        let label = sanitize_text(&f.path);
                        // Marks fit only a path that is shown as it is.
                        marks.push(if label == f.path { f.at } else { Vec::new() });
                        MenuItem {
                            label,
                            detail: String::new(),
                            tag: String::new(),
                        }
                    })
                    .collect();
                (
                    header,
                    items,
                    self.file_selected,
                    if folder {
                        vec![
                            ("↑↓", "Navigate"),
                            ("Tab", "Open"),
                            ("Enter", "Insert"),
                            ("Esc", "Close"),
                        ]
                    } else {
                        vec![("↑↓", "Navigate"), ("Tab", "Insert"), ("Esc", "Close")]
                    },
                )
            } else {
                let s = self.editor.suggestions();
                if s.is_empty() || self.approval.is_some() {
                    return false;
                }
                let header = format!(
                    "{} {}",
                    paint(fg(BRIGHT).bold(), "Commands"),
                    paint(fg(GRAY), &s.len().to_string())
                );
                let tags = crate::settings::current().slash_menu_categories;
                let items = s
                    .into_iter()
                    .map(|s| MenuItem {
                        label: s.label,
                        detail: s.detail,
                        tag: if tags { s.tag } else { String::new() },
                    })
                    .collect();
                (
                    header,
                    items,
                    self.slash_selected,
                    vec![
                        ("↑↓", "Navigate"),
                        ("Enter", "Use"),
                        ("Tab", "Complete"),
                        ("Esc", "Close"),
                    ],
                )
            };
        rows.push(rule(w));
        rows.push(header);
        rows.push(String::new());
        if let Some(m) = &self.menu {
            if m.loading {
                rows.push(paint(fg(GRAY), "  Loading models…"));
            } else if items.is_empty() {
                rows.push(paint(fg(GRAY), "  No models found."));
            }
            for warn in &m.warnings {
                rows.push(paint(
                    fg(YELLOW),
                    &format!("  {}", one_line(warn, w.saturating_sub(2).max(1))),
                ));
            }
        }
        if self.settings.is_some() && items.is_empty() {
            rows.push(paint(fg(GRAY), "  No matching settings."));
        }
        if self.efforts.is_some() && items.is_empty() {
            rows.push(paint(fg(GRAY), "  No matching thinking levels."));
        }
        if self.modes.is_some() && items.is_empty() {
            rows.push(paint(fg(GRAY), "  No matching modes."));
        }
        if self.themes.is_some() && items.is_empty() {
            rows.push(paint(fg(GRAY), "  No matching themes."));
        }
        if self.help.is_some() && items.is_empty() {
            rows.push(paint(fg(GRAY), "  No matching commands."));
        }
        if self.sessions.is_some() && items.is_empty() {
            rows.push(paint(fg(GRAY), "  No saved sessions found."));
        }
        let selected = selected.min(items.len().saturating_sub(1));
        let start = selected.saturating_sub(shown_rows - 1);
        let label_w = items
            .iter()
            .map(|i| i.label.chars().count())
            .max()
            .unwrap_or(0)
            .min(32)
            + 3;
        for (i, item) in items.iter().enumerate().skip(start).take(shown_rows) {
            let sel = i == selected;
            let lead = if sel {
                paint(fg(BRIGHT), "› ")
            } else {
                "  ".into()
            };
            // Rows without a detail column give the label all the room left of the tag.
            let tag_w = visible_width(&item.tag);
            let label_w = if item.detail.is_empty() {
                w.saturating_sub(tag_w + 6).max(1)
            } else {
                label_w.max(1)
            };
            let label = truncate(&item.label, label_w - 1);
            let label = if item.detail.is_empty() {
                label
            } else {
                format!("{label:<label_w$}")
            };
            let base = if sel { fg(BRIGHT).bold() } else { fg(MID) };
            let label = match marks.get(i) {
                Some(at) if !at.is_empty() => {
                    let on = (0..label.chars().count()).map(|c| at.contains(&c));
                    super::menu::highlight_at(
                        &label,
                        on.collect(),
                        base,
                        fg(YELLOW).bold().underline(),
                    )
                }
                _ => paint(base, &label),
            };
            let room = w.saturating_sub(label_w + 4 + tag_w);
            let left = format!(
                "{lead}{label}{}",
                paint(fg(GRAY), &truncate(&item.detail, room))
            );
            rows.push(spread(&left, &paint(fg(GRAY), &item.tag), w));
        }
        rows.push(rule(w));
        let range = if items.is_empty() {
            String::new()
        } else {
            format!("{}–{}", start + 1, (start + shown_rows).min(items.len()))
        };
        rows.push(spread(&hints(&keys), &paint(fg(GRAY), &range), w));
        true
    }

    fn draw_pane(&mut self) {
        if !self.out.on {
            return;
        }
        let (rows, row, col) = self.pane();
        let _ = queue!(self.out, Sync(true));
        for (i, r) in rows.iter().enumerate() {
            if i > 0 {
                let _ = self.out.write_all(b"\r\n");
            }
            let _ = self.out.write_all(chrome::fold(r).as_bytes());
        }
        let up = rows.len().saturating_sub(1).saturating_sub(row);
        if up > 0 {
            let _ = queue!(self.out, cursor::MoveUp(up as u16));
        }
        let _ = queue!(self.out, cursor::MoveToColumn(col as u16), Sync(false));
        let _ = self.out.flush();
        self.pane_rows = rows.len();
        self.cursor_row = row;
    }

    /// Busy time without the waits for the user.
    fn working_time(&self, start: Instant) -> Duration {
        let waiting = self.pause_start.map_or(Duration::ZERO, |t| t.elapsed());
        start.elapsed().saturating_sub(self.paused + waiting)
    }

    /// Stop the turn clock while an approval or question waits for the user.
    fn sync_clock(&mut self) {
        let waiting = self.busy.is_some()
            && (self.approval.is_some() || self.question.is_some() || self.compacting.is_some());
        match (waiting, self.pause_start) {
            (true, None) => self.pause_start = Some(Instant::now()),
            (false, Some(t)) => {
                self.paused += t.elapsed();
                self.pause_start = None;
            }
            _ => {}
        }
    }

    /// "• title · nyq" while working, "title · nyq" otherwise; the title is
    /// the session's, else the workspace folder.
    fn window_title(&self) -> String {
        let folder = std::path::Path::new(&self.footer.cwd)
            .file_name()
            .map(|f| f.to_string_lossy().to_string());
        let base = Some(self.footer.title.clone())
            .filter(|t| !t.trim().is_empty())
            .or(folder)
            .unwrap_or_default();
        let base = one_line(&base, 60);
        let state = if self.busy.is_some() { "• " } else { "" };
        if base.is_empty() {
            format!("{state}nyq")
        } else {
            format!("{state}{base} · nyq")
        }
    }

    fn sync_window_title(&mut self) {
        let title = self.window_title();
        if title != self.window_title {
            let _ = write!(self.out, "\x1b]0;{title}\x07");
            self.window_title = title;
        }
    }

    pub fn redraw(&mut self) {
        self.sync_clock();
        // Its title and state show on the other screens too.
        let model = match &self.footer.effort {
            Some(effort) => format!("{} {effort}", self.footer.model),
            None => self.footer.model.clone(),
        };
        instances::publish(self.instance, &self.footer.title, &model, self.state());
        if !self.out.on {
            return;
        }
        self.sync_window_title();
        if self.viewer.is_some() {
            // The viewer covers the screen; it follows new output.
            return self.draw_viewer(false);
        }
        self.clear_pane();
        self.draw_pane();
    }

    /// Print finished rows into the scrollback above the pane, wrapped to
    /// the width with a hanging indent.
    fn emit(&mut self, rows: &[String]) {
        if self.viewer.is_some() {
            self.deferred.extend_from_slice(rows);
            return self.draw_viewer(false);
        }
        if self.out.on {
            self.clear_pane();
            for r in rows {
                for line in wrap_row(r, self.width) {
                    let _ = self.out.write_all(chrome::fold(&line).as_bytes());
                    let _ = self.out.write_all(b"\r\n");
                }
            }
        } else {
            self.missed += rows.len();
        }
        self.recent.extend(rows.iter().cloned());
        let excess = self.recent.len().saturating_sub(RECENT_ROWS);
        self.recent.drain(..excess);
        self.draw_pane();
    }

    /// The screen after a resize: the latest rows wrapped to the new width
    /// and the pane below them, painted from the top. Rows the terminal
    /// reflowed (or tore) on screen are overwritten instead of left behind.
    fn reflow(&mut self) {
        if self.viewer.is_some() {
            return self.draw_viewer(false);
        }
        self.repaint(None, 0);
    }

    /// Paint from the top: `head`, the latest rows that fit and at least the
    /// last `missed` ones (more than fit scroll up), then the pane.
    fn repaint(&mut self, head: Option<&str>, missed: usize) {
        let mut room = self
            .height
            .saturating_sub(self.pane().0.len() + usize::from(head.is_some()));
        let mut rows = std::collections::VecDeque::new();
        for (i, r) in self.recent.iter().rev().enumerate() {
            if i >= missed && rows.len() >= room {
                break;
            }
            for line in wrap_row(r, self.width).into_iter().rev() {
                rows.push_front(line);
            }
            if i < missed {
                room = room.max(rows.len());
            }
        }
        let excess = rows.len().saturating_sub(room);
        rows.drain(..excess);
        let _ = queue!(
            self.out,
            Sync(true),
            cursor::MoveTo(0, 0),
            terminal::Clear(terminal::ClearType::FromCursorDown)
        );
        for r in head
            .map(|h| clip_width(h, self.width))
            .into_iter()
            .chain(rows)
        {
            let _ = self.out.write_all(chrome::fold(&r).as_bytes());
            let _ = self.out.write_all(b"\r\n");
        }
        self.pane_rows = 0;
        self.cursor_row = 0;
        self.draw_pane();
    }

    /// Start a new block, separated from the previous one by a blank line.
    fn begin(&mut self, block: Block) -> Vec<String> {
        let gap =
            self.last_block != Block::None && (self.last_block != block || block == Block::User);
        self.last_block = block;
        if gap {
            vec![String::new()]
        } else {
            Vec::new()
        }
    }

    // ------------------------------------------------------------ content

    pub fn print_info(&mut self, text: &str, style: Style) {
        let text = sanitize_text(text);
        self.log.info(&super::render::strip_ansi(&text));
        self.print_styled_info(&text, style);
    }

    pub(super) fn print_styled_info(&mut self, text: &str, style: Style) {
        self.flush_all();
        let mut rows = self.begin(Block::Info);
        rows.extend(text.lines().map(|l| paint(style, l)));
        self.emit(&rows);
    }

    /// Trusted styled info (for nyq's own hyperlinks): logged plain, then
    /// printed without stripping its terminal escapes.
    pub(super) fn print_trusted_info(&mut self, text: &str, style: Style) {
        self.log.info(&super::render::strip_ansi(text));
        self.print_styled_info(text, style);
    }

    /// The startup banner, sized to the terminal, with a tip that changes
    /// from launch to launch.
    pub fn print_banner(&mut self, version: &str) {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as usize);
        let rows = chrome::banner(version, &self.footer, &self.keys, self.width, seed);
        self.print_styled_info(&rows.join("\n"), Style::new());
    }

    /// Rows that should each stay on one screen line (listings).
    pub fn print_list(&mut self, lines: &[String]) {
        self.log.info(&sanitize_text(&lines.join("\n")));
        let w = self.width;
        let rows: Vec<String> = lines.iter().map(|l| list_row(l, w)).collect();
        self.flush_all();
        let mut out = self.begin(Block::Info);
        out.extend(rows);
        self.emit(&out);
    }

    pub fn print_error(&mut self, text: &str) {
        let text = sanitize_text(text);
        self.log.info(&format!("error: {text}"));
        self.flush_all();
        let mut rows = self.begin(Block::Info);
        for (i, l) in text.lines().enumerate() {
            let lead = if i == 0 {
                paint(fg(RED), "● ")
            } else {
                "  ".into()
            };
            rows.push(format!("{lead}{}", paint(fg(MID), l)));
        }
        self.emit(&rows);
    }

    pub fn print_user(&mut self, text: &str) {
        let text = sanitize_text(text);
        self.log.user(&text);
        self.flush_all();
        let mut rows = self.begin(Block::User);
        let fancy = chrome::fancy();
        for (i, line) in text.trim().lines().enumerate() {
            if !fancy {
                rows.push(format!(
                    "{} {}",
                    paint(fg(BRIGHT), "┃"),
                    paint(Style::new().bold(), line)
                ));
                continue;
            }
            let lead = if i == 0 {
                paint(fg(chrome::ACCENT).bold(), "›")
            } else {
                " ".into()
            };
            rows.push(format!("{lead} {}", paint(fg(BRIGHT).bold(), line)));
        }
        self.emit(&rows);
    }

    pub fn print_markdown(&mut self, text: &str) {
        let text = sanitize_text(text);
        self.log.text(&text, false);
        self.log.end_message();
        self.flush_all();
        let mut rows = self.begin(Block::Text);
        self.md = Markdown::default();
        self.fence = None;
        self.table.clear();
        for l in text.trim().lines() {
            self.md_line(l, &mut rows);
        }
        self.flush_table(&mut rows);
        self.emit(&rows);
    }

    /// A finished tool call (resumed transcripts and `!` commands).
    pub fn print_tool(&mut self, tool: &str, summary: &str, output: Option<&ToolOutput>) {
        self.flush_all();
        self.tool_start(tool, summary);
        match output {
            Some(o) => self.tool_end(o),
            None => {
                if let Some(t) = self.tools.last_mut() {
                    t.status = Status::Ok;
                }
            }
        }
    }

    /// Feed one finished markdown line into `out`; table lines are held back
    /// until the table ends.
    fn md_line(&mut self, line: &str, out: &mut Vec<String>) {
        if self.fence.is_none() {
            match self.table.len() {
                1 if is_table_sep(line)
                    && table_cells(line).len() == table_cells(&self.table[0]).len() =>
                {
                    return self.table.push(line.into())
                }
                n if n >= 2 && line.contains('|') => return self.table.push(line.into()),
                _ => self.flush_table(out),
            }
            let t = line.trim_start();
            if line.contains('|') && !t.starts_with("```") && !t.starts_with("~~~") {
                return self.table.push(line.into());
            }
        }
        out.push(self.render_line(line));
    }

    /// Emit held-back table lines: laid out if they form a table, else as text.
    fn flush_table(&mut self, out: &mut Vec<String>) {
        let lines = std::mem::take(&mut self.table);
        if lines.len() >= 2 {
            out.extend(self.table_rows(&lines));
        } else {
            for l in lines {
                out.push(self.render_line(&l));
            }
        }
    }

    fn table_rows(&self, lines: &[String]) -> Vec<String> {
        table(lines, self.width.saturating_sub(2), true)
            .into_iter()
            .map(|r| format!("  {r}"))
            .collect()
    }

    /// Markdown line, indented, with framed and highlighted code blocks.
    fn render_line(&mut self, line: &str) -> String {
        if let Some(f) = &mut self.fence {
            if f.closes(line) {
                self.fence = None;
                return format!("  {}", chrome::fence_close());
            }
            return format!("  {}", f.code_line(line, true));
        }
        if let Some(f) = Fence::open(line) {
            let row = format!("  {}", chrome::fence_open(&sanitize_text(&f.lang)));
            self.fence = Some(f);
            return row;
        }
        format!("  {}", self.md.line(line, true))
    }

    fn stream(&mut self, block: Block, text: &str) {
        let text = sanitize_text(text);
        self.log.text(&text, block == Block::Reasoning);
        if self.live_block != block {
            self.flush_live();
            self.flush_tools();
            self.live_block = block;
            if block == Block::Reasoning {
                self.thinking_since = Some(Instant::now());
                self.set_label("Thinking");
            } else {
                self.set_label("Working");
            }
        }
        self.live.push_str(&text);
        if block == Block::Reasoning {
            self.redraw();
            return;
        }
        if let Some(i) = self.live.rfind('\n') {
            let done: String = self.live.drain(..=i).collect();
            let mut rows = self.begin(block);
            for line in done.trim_end_matches('\n').split('\n') {
                self.md_line(line, &mut rows);
            }
            self.emit(&rows);
        } else {
            self.redraw();
        }
    }

    fn flush_live(&mut self) {
        let block = self.live_block;
        self.live_block = Block::None;
        if self.live.is_empty() && self.table.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.live);
        let mut rows = self.begin(block);
        if block == Block::Reasoning {
            let secs = self
                .thinking_since
                .take()
                .map_or(0, |t| t.elapsed().as_secs());
            rows.push(paint(
                fg(GRAY).italic(),
                &thinking_summary(&text, secs, self.width),
            ));
        } else {
            if !text.is_empty() {
                self.md_line(&text, &mut rows);
            }
            self.flush_table(&mut rows);
        }
        self.emit(&rows);
    }

    /// Commit the running tool group to the scrollback.
    fn flush_tools(&mut self) {
        if self.tools.is_empty() {
            return;
        }
        let mut rows = self.begin(Block::Tools);
        self.tool_rows(&mut rows, false);
        self.tools.clear();
        self.emit(&rows);
    }

    fn flush_all(&mut self) {
        self.flush_live();
        self.flush_tools();
    }

    fn tool_start(&mut self, tool: &str, summary: &str) {
        self.flush_live();
        self.log.tool_start(tool, summary);
        if self.busy.is_some() {
            let kind = tool_kind(tool);
            match self.tally.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, n)) => *n += 1,
                None => self.tally.push((kind, 1)),
            }
        }
        let (verb, target) = describe_tool(tool, summary);
        self.tools.push(ToolRow {
            tool: tool.into(),
            verb,
            target,
            note: String::new(),
            detail: Vec::new(),
            status: Status::Running,
            diff: None,
            started: Instant::now(),
            took: None,
        });
        self.set_label(&format!("Running {}", tool.replace('_', " ")));
        self.redraw();
    }

    fn tool_end(&mut self, output: &ToolOutput) {
        let running = self
            .tools
            .iter_mut()
            .rev()
            .find(|t| t.status == Status::Running);
        self.log.tool_end(
            &output.content,
            output.display.as_deref(),
            output.is_error,
            running.as_ref().map(|t| t.started.elapsed()),
        );
        let Some(t) = running else {
            return;
        };
        t.status = if output.is_error {
            Status::Failed
        } else {
            Status::Ok
        };
        t.took = Some(t.started.elapsed());
        if let Some(d) = output.display.as_deref().filter(|d| looks_like_diff(d)) {
            t.note = diff_stat(d);
            if !output.is_error
                && matches!(
                    t.tool.as_str(),
                    "edit_file" | "write_file" | "multi_edit" | "edit_range" | "apply_patch"
                )
            {
                t.diff = Some(sanitize_text(d));
            }
        }
        let lines: Vec<&str> = output
            .content
            .trim_end()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        if output.is_error {
            t.detail = lines.iter().take(3).map(|l| sanitize_text(l)).collect();
        } else if t.tool == "bash" && !lines.is_empty() {
            let skip = lines.len().saturating_sub(3);
            if skip > 0 {
                t.detail.push(format!("… {skip} lines more"));
            }
            t.detail
                .extend(lines[skip..].iter().map(|l| sanitize_text(l)));
        }
        self.set_label("Working");
        self.redraw();
    }

    /// "Compacting 66%" and its own time, unless the user is stopping it.
    fn compaction_progress(&self) -> Option<(String, String)> {
        let (percent, since) = self.compacting?;
        let stopping = self.cancel.as_ref().is_some_and(|c| c.is_cancelled());
        (!stopping).then(|| {
            (
                format!("Compacting {percent}%"),
                crate::agent::short_time(since.elapsed()),
            )
        })
    }

    fn set_compacting(&mut self, percent: Option<u8>) {
        self.compacting = percent.map(|percent| {
            let since = self
                .compacting
                .map_or_else(Instant::now, |(_, since)| since);
            (percent, since)
        });
        self.redraw();
    }

    fn set_label(&mut self, label: &str) {
        // Once the user asked to stop, progress updates don't hide that the
        // turn is winding down rather than working.
        let stopping = self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled);
        if let Some((l, _)) = &mut self.busy {
            *l = one_line(if stopping { STOPPING } else { label }, 120);
        }
    }

    /// Ask the running work to stop. The working line says "Stopping" until
    /// the turn has actually ended (commands killed, results saved).
    fn interrupt(&mut self) {
        if let Some(c) = &self.cancel {
            c.cancel();
            self.set_label(STOPPING);
        }
    }

    // ------------------------------------------------------------ state

    pub fn set_busy(&mut self, label: Option<&str>, cancel: Option<CancellationToken>) {
        if label.is_none() {
            self.flush_all();
            // A subagent may work on after the turn, and still wait for this.
            self.approval = self.approval.take().filter(|a| a.origin.is_some());
            self.question.take();
        }
        self.busy = label.map(|l| (l.to_string(), Instant::now()));
        self.paused = Duration::ZERO;
        self.pause_start = None;
        self.compacting = None;
        // The turn may have added or removed files.
        self.files = None;
        self.tally.clear();
        self.turn_tokens = (0, 0);
        if self.closing {
            // Closed just as this began.
            cancel.iter().for_each(CancellationToken::cancel);
        }
        self.cancel = cancel;
        self.redraw();
    }

    /// End a non-agent busy period (`!cmd`, `/compact`, `/mcp login`): text
    /// typed meanwhile goes back to the input instead of waiting in a queue
    /// that only agent turns drain.
    pub fn idle(&mut self) {
        self.set_busy(None, None);
        self.dequeue();
        self.redraw();
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    /// Move every queued message back into the editor (after an interrupt or
    /// on alt+up).
    pub fn dequeue(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let mut parts: Vec<String> = self.queue.drain(..).map(|(_, t)| t).collect();
        if !self.editor.is_empty() {
            parts.push(self.editor.text());
        }
        self.editor.set_text(&parts.join("\n\n"));
        self.save_queue();
    }

    /// Everything that waits, for the turn after this one.
    pub fn take_queue(&mut self) -> Vec<String> {
        let waiting = self.queue.drain(..).map(|(_, text)| text).collect();
        self.save_queue();
        waiting
    }

    /// Keep the messages that wait next to the session, so that they are not
    /// lost if nyq stops before the model gets them.
    fn save_queue(&mut self) {
        let Some(path) = self.session.as_ref().filter(|_| !self.closing) else {
            return;
        };
        let waiting: Vec<Unsent> = self
            .queue
            .iter()
            .filter(|(_, text)| !is_slash_command(text))
            .map(|(_, text)| Unsent {
                text: text.clone(),
                images: self
                    .attachments
                    .iter()
                    .filter(|a| text.contains(&a.token()))
                    .map(|a| (a.id, a.label.clone(), a.image.clone()))
                    .collect(),
            })
            .collect();
        if waiting.is_empty() && self.queue_saved == 0 {
            return;
        }
        self.queue_saved = waiting.len();
        if let Err(e) = crate::session::history::save_queue(path, &waiting) {
            self.hint = Some(format!("could not save the waiting messages: {e}"));
        }
    }

    /// Put messages (and their images) in front of the draft.
    pub fn restore(&mut self, messages: Vec<Unsent>) {
        let mut parts = Vec::new();
        for Unsent { mut text, images } in messages {
            for (id, label, image) in images {
                let next = self.attachments.iter().map(|a| a.id).max().unwrap_or(0) + 1;
                // Numbers from two sessions can meet; the later one moves.
                let taken = self.attachments.iter().any(|a| a.id == id);
                let a = Attachment {
                    id: if taken { next } else { id },
                    label: sanitize_text(&label),
                    image,
                };
                text = text.replace(&format!("[Image #{id}]"), &a.token());
                self.attachments.push(a);
            }
            parts.push(text);
        }
        if !self.editor.is_empty() {
            parts.push(self.editor.text());
        }
        self.editor.set_text(&parts.join("\n\n"));
        self.redraw();
    }

    /// Copy text to the clipboard: a native tool when one is available, and
    /// always the OSC 52 terminal escape (works over SSH in most terminals).
    /// What a trace says about the screen.
    pub fn diagnostics(&self) -> serde_json::Value {
        serde_json::json!({
            "width": self.width, "height": self.height, "pane_rows": self.pane_rows,
            "cursor_row": self.cursor_row, "rows_missed_off_screen": self.missed,
            "queued_messages": self.queue.len(), "style": crate::settings::current().ui_style,
            "keyboard_enhanced": KEYBOARD_ENHANCED.load(Ordering::SeqCst),
        })
    }

    pub fn copy_osc52(&mut self, text: &str) {
        use base64::Engine;
        let osc = format!(
            "\x1b]52;c;{}\x07",
            base64::engine::general_purpose::STANDARD.encode(text)
        );
        let _ = self.out.write_all(osc.as_bytes());
        let _ = self.out.flush();
    }

    /// Ctrl+Z: give the terminal back to the shell and stop (job control);
    /// on `fg`, take it again and repaint.
    #[cfg(unix)]
    fn suspend(&mut self) {
        self.clear_pane();
        let _ = self.out.flush();
        let enhanced = KEYBOARD_ENHANCED.load(Ordering::SeqCst);
        restore_terminal();
        // SAFETY: raising a signal in our own process; the default action
        // stops it until SIGCONT.
        unsafe {
            libc::raise(libc::SIGTSTP);
        }
        let _ = terminal::enable_raw_mode();
        let _ = execute!(self.out, crossterm::event::EnableBracketedPaste);
        if enhanced {
            let _ = execute!(
                self.out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
        self.redraw();
    }

    /// Open the model switcher; `models` arrive later via `set_models`.
    pub fn open_models(&mut self) {
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.menu = Some(ModelMenu {
            choices: Vec::new(),
            tabs: vec!["All".into()],
            tab: 0,
            filter: String::new(),
            selected: 0,
            loading: true,
            warnings: Vec::new(),
            steps: None,
        });
        self.redraw();
    }

    pub fn set_models(&mut self, choices: Vec<ModelChoice>, warnings: Vec<String>) {
        let Some(m) = &mut self.menu else { return };
        let mut tabs = vec!["All".to_string()];
        for c in &choices {
            if !tabs.contains(&c.provider) {
                tabs.push(c.provider.clone());
            }
        }
        m.selected = choices
            .iter()
            .position(|c| c.provider == self.footer.provider && c.model == self.footer.model)
            .unwrap_or(0);
        m.choices = choices;
        m.tabs = tabs;
        m.warnings = warnings;
        m.loading = false;
        self.redraw();
    }

    /// Open the model switcher on already listed models, filtered by `filter`.
    pub fn show_models(&mut self, choices: Vec<ModelChoice>, warnings: Vec<String>, filter: &str) {
        self.open_models();
        self.set_models(choices, warnings);
        if let Some(m) = &mut self.menu {
            m.filter = filter.to_string();
            m.selected = 0;
        }
        self.redraw();
    }

    /// Open the session picker over `all` (as from `session::list`).
    pub fn open_sessions(
        &mut self,
        all: Vec<Meta>,
        cwd: &std::path::Path,
        current: Option<&str>,
        everywhere: bool,
    ) {
        self.menu = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        let mut menu = SessionMenu::new(all, cwd, current);
        menu.all |= everywhere;
        self.sessions = Some(menu);
        self.redraw();
    }

    fn on_sessions_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        let Some(m) = &mut self.sessions else { return };
        let count = m.visible().len();
        match key.code {
            KeyCode::Esc => self.sessions = None,
            KeyCode::Char('c')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.sessions = None
            }
            KeyCode::Up => {
                m.selected = m.selected.checked_sub(1).unwrap_or(count.saturating_sub(1))
            }
            KeyCode::Down => {
                m.selected = if count == 0 {
                    0
                } else {
                    (m.selected + 1) % count
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                m.all = !m.all;
                m.selected = 0;
            }
            KeyCode::Backspace => {
                m.filter.pop();
                m.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(id) = m.visible().get(m.selected).map(|m| m.id.clone()) {
                    let _ = commands.send(Command::Resume(id));
                    self.sessions = None;
                }
            }
            KeyCode::Char(ch) if text_key(key, ch) => {
                m.filter.push(ch);
                m.selected = 0;
            }
            _ => {}
        }
        self.redraw();
    }

    /// Session state for the settings menu.
    fn live(&self) -> crate::settings::Live {
        let f = &self.footer;
        crate::settings::Live {
            model: if f.provider.is_empty() {
                f.model.clone()
            } else {
                format!("{} · {}", f.provider, f.model)
            },
            effort: f.effort.clone(),
            efforts: f.efforts.clone(),
            fast: f.fast,
            fast_supported: f.fast_supported,
            models: f.models.clone(),
            permission_mode: if f.permission_mode.is_empty() {
                "ask".into()
            } else {
                f.permission_mode.clone()
            },
        }
    }

    /// Open the settings menu on `category`.
    pub fn open_settings(&mut self, category: crate::settings::Category) {
        self.menu = None;
        self.sessions = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.settings = Some(super::settings::SettingsMenu::new(category));
        self.redraw();
    }

    /// Pick a thinking level without opening settings.
    pub fn open_efforts(&mut self) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.efforts = Some(super::effort_menu::EffortMenu::new(
            &self.footer.efforts,
            self.footer.effort.as_deref(),
        ));
        self.redraw();
    }

    /// Open the permission-mode switcher.
    pub fn open_permission_modes(&mut self) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.efforts = None;
        self.modes = Some(super::mode_menu::ModeMenu::new());
        self.redraw();
    }

    /// Open the `/help` menu over every command the editor knows.
    pub fn open_help(&mut self) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.help = Some(super::help_menu::HelpMenu::new(self.editor.commands()));
        self.redraw();
    }

    /// Open the `/skills` menu over `entries`; Ctrl+O copies into `targets`.
    pub fn open_skills(
        &mut self,
        entries: Vec<super::skills_menu::Entry>,
        targets: super::skills_menu::Targets,
    ) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.tools_menu = None;
        self.mcp_menu = None;
        self.skills = Some(super::skills_menu::SkillsMenu::new(entries, targets));
        self.redraw();
    }

    /// Open the `/tools` menu over `entries`.
    pub fn open_tools(&mut self, entries: Vec<super::tools_menu::Entry>) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = Some(super::tools_menu::ToolsMenu::new(entries));
        self.redraw();
    }

    /// Open the `/mcp` menu over `entries`.
    pub fn open_mcp(&mut self, entries: Vec<super::mcp_menu::Entry>) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.close_themes();
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = Some(super::mcp_menu::McpMenu::new(entries));
        self.redraw();
    }

    /// Whether the `/mcp` menu is open (to refresh it after a change).
    pub fn mcp_open(&self) -> bool {
        self.mcp_menu.is_some()
    }

    /// New entries for the open `/mcp` menu.
    pub fn refresh_mcp(&mut self, entries: Vec<super::mcp_menu::Entry>) {
        if let Some(m) = &mut self.mcp_menu {
            m.set_entries(entries);
            self.redraw();
        }
    }

    /// Update the entries of the open `/mcp` menu in place.
    pub fn update_mcp(&mut self, update: impl FnMut(&mut super::mcp_menu::Entry)) {
        if let Some(m) = &mut self.mcp_menu {
            m.update(update);
        }
    }

    /// Open the theme picker; moving through it previews each theme.
    pub fn open_themes(&mut self) {
        self.menu = None;
        self.sessions = None;
        self.settings = None;
        self.modes = None;
        self.efforts = None;
        self.help = None;
        self.skills = None;
        self.tools_menu = None;
        self.mcp_menu = None;
        self.themes = Some(super::theme_menu::ThemeMenu::new(
            crate::themes::names(&self.home),
            &crate::settings::current().theme,
        ));
        self.redraw();
    }

    /// Close the theme picker and drop its preview.
    fn close_themes(&mut self) {
        if self.themes.take().is_some() {
            super::theme::apply_setting(&crate::settings::current().theme);
        }
    }

    /// Whether the `/skills` menu is open (to refresh it after a change).
    pub fn skills_open(&self) -> bool {
        self.skills.is_some()
    }

    /// Whether the `/tools` menu is open (to refresh it after a change).
    pub fn tools_open(&self) -> bool {
        self.tools_menu.is_some()
    }

    /// New entries for the open `/skills` menu.
    pub fn refresh_skills(&mut self, entries: Vec<super::skills_menu::Entry>) {
        if let Some(m) = &mut self.skills {
            m.set_entries(entries);
            self.redraw();
        }
    }

    /// New entries for the open `/tools` menu.
    pub fn refresh_tools(&mut self, entries: Vec<super::tools_menu::Entry>) {
        if let Some(m) = &mut self.tools_menu {
            m.set_entries(entries);
            self.redraw();
        }
    }

    /// Show a command's result in the open `/skills` or `/tools` menu.
    /// Returns false when neither is open (print it instead).
    pub fn menu_notice(&mut self, msg: &str, error: bool) -> bool {
        let notice = Some((one_line(msg, 500), error));
        if let Some(m) = &mut self.skills {
            m.busy = None;
            m.notice = notice;
        } else if let Some(m) = &mut self.tools_menu {
            m.notice = notice;
        } else if let Some(m) = &mut self.mcp_menu {
            m.notice = notice;
        } else {
            return false;
        }
        self.redraw();
        true
    }

    /// Send a command a menu asked for, or queue it while a turn runs.
    fn submit_from_menu(&mut self, cmd: String, commands: &mpsc::UnboundedSender<Command>) {
        if self.instance_command(&cmd) {
            return;
        }
        if self.is_busy() {
            self.hint = Some(format!("{cmd} runs when the current task finishes"));
            self.queue.push((Queued::FollowUp, cmd));
        } else {
            let _ = commands.send(Command::Submit(cmd));
        }
    }

    fn on_skills_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::skills_menu::Action;
        let Some(m) = &mut self.skills else { return };
        let known: Vec<String> = self
            .editor
            .commands()
            .iter()
            .map(|(c, _)| c.clone())
            .collect();
        // `/tools` is a command even when `--debug` keeps it out of the menus.
        match m.on_key(key, |c| c == "/tools" || known.iter().any(|k| k == c)) {
            Action::None => {}
            Action::Close => self.skills = None,
            Action::Insert(text) => {
                self.skills = None;
                self.editor.set_text(&text);
            }
            Action::Send(text) => {
                self.skills = None;
                self.remember(&text);
                self.submit_from_menu(text, commands);
            }
            Action::View(id) => {
                let Some(e) = m.entry(&id) else { return };
                let body = crate::skills::raw_text(&e.skill).unwrap_or_else(|err| err);
                let text = format!("{}\n\n{}", e.info.join("\n"), body.trim_end());
                // The menu stays open under the viewer.
                return self.open_review(&format!("Skill {id}"), &text);
            }
            // The menu stays open; the app loop refreshes it afterwards.
            Action::Run(cmd) => self.submit_from_menu(cmd, commands),
        }
        self.redraw();
    }

    fn on_tools_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::tools_menu::Action;
        let Some(m) = &mut self.tools_menu else {
            return;
        };
        match m.on_key(key) {
            Action::None => {}
            Action::Close => self.tools_menu = None,
            Action::View(name) => {
                let Some(e) = m.entry(&name) else { return };
                let text = super::tools_menu::detail(e);
                // The menu stays open under the viewer.
                return self.open_review(&format!("Tool {name}"), &text);
            }
            Action::Run(cmd) => self.submit_from_menu(cmd, commands),
        }
        self.redraw();
    }

    fn on_mcp_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::mcp_menu::Action;
        let Some(m) = &mut self.mcp_menu else { return };
        match m.on_key(key) {
            Action::None => {}
            Action::Close => self.mcp_menu = None,
            Action::Run(cmd) => self.submit_from_menu(cmd, commands),
        }
        self.redraw();
    }

    fn on_help_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::help_menu::Action;
        let Some(m) = &mut self.help else { return };
        match m.on_key(key) {
            Action::None => {}
            Action::Close => self.help = None,
            Action::Insert(text) => {
                self.help = None;
                self.editor.set_text(&text);
            }
            Action::Run(cmd) => {
                self.help = None;
                self.remember(&cmd);
                if self.is_busy() {
                    self.hint = Some(format!("{cmd} runs when the current task finishes"));
                    self.queue.push((Queued::FollowUp, cmd));
                } else {
                    let _ = commands.send(Command::Submit(cmd));
                }
            }
        }
        self.redraw();
    }

    fn on_efforts_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::effort_menu::Action;
        let Some(m) = &mut self.efforts else { return };
        match m.on_key(key) {
            Action::None => {}
            Action::Close => self.efforts = None,
            Action::Select(value) => {
                self.efforts = None;
                self.submit_from_menu(format!("/effort {value}"), commands);
            }
        }
        self.redraw();
    }

    fn on_modes_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::mode_menu::Action;
        let Some(m) = &mut self.modes else { return };
        match m.on_key(key) {
            Action::None => {}
            Action::Close => self.modes = None,
            Action::Select(id) => {
                self.modes = None;
                if id == "rules" {
                    let _ = commands.send(Command::Submit("/permissions rules".into()));
                } else {
                    if self.is_busy() {
                        self.hint = Some("Applies when the current task finishes.".into());
                    }
                    self.footer.permission_mode = id.to_string();
                    let _ = commands.send(Command::SetPermissionMode(id.to_string()));
                }
            }
        }
        self.redraw();
    }

    fn on_themes_key(&mut self, key: KeyEvent) {
        use super::theme_menu::Action;
        let Some(m) = &mut self.themes else { return };
        match m.on_key(key) {
            Action::None => {}
            Action::Preview(name) => super::theme::preview(&name),
            Action::Close => self.close_themes(),
            Action::Select(name) => {
                self.hint = Some(
                    match crate::settings::update(&self.home, |s| s.theme = name.clone()) {
                        Ok((_, notice)) => notice.unwrap_or_else(|| format!("Theme: {name}.")),
                        Err(e) => format!("Could not save settings: {e:#}"),
                    },
                );
                self.close_themes();
            }
        }
        self.redraw();
    }

    fn on_settings_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::settings::MenuAction;
        use crate::settings::Id;
        let current = crate::settings::current();
        let live = self.live();
        let Some(m) = &mut self.settings else { return };
        match m.on_key(key, &current, &live) {
            MenuAction::None => {}
            MenuAction::Close => self.settings = None,
            MenuAction::OpenModels => {
                self.settings = None;
                let _ = commands.send(Command::Submit("/model".into()));
            }
            MenuAction::Change(id, value) => {
                let mut next = current.clone();
                if crate::settings::apply(id, &value, &mut next) {
                    match crate::settings::update(&self.home, |s| *s = next.clone()) {
                        Ok((saved, notice)) => {
                            self.footer.segments = saved.statusline;
                            crate::agent::set_auto_compact_percent(saved.auto_compact);
                            super::theme::set_colors(&saved.theme_colors);
                            self.hint = notice;
                        }
                        Err(e) => self.hint = Some(format!("Could not save settings: {e:#}")),
                    }
                    if id == Id::Theme {
                        super::theme::apply_setting(&value);
                    }
                    if id == Id::UiStyle {
                        chrome::set_style(&value);
                    }
                    if id == Id::Sandbox {
                        self.hint = Some("The default sandbox applies from the next start.".into());
                    }
                    if id == Id::AutoUpgrade {
                        if value == "off" {
                            if let Some(u) = &self.upgrader {
                                u.stop();
                            }
                        } else {
                            self.hint = Some("Auto-upgrade starts with the next session.".into());
                        }
                    }
                } else {
                    // Session settings belong to the app loop; show them at once.
                    match id {
                        Id::Effort => {
                            self.footer.effort = Some(value.clone()).filter(|v| v != "auto")
                        }
                        Id::Fast => self.footer.fast = value == "on",
                        Id::Permission => self.footer.permission_mode = value.clone(),
                        _ => {}
                    }
                    if self.is_busy() {
                        self.hint = Some("Applies when the current task finishes.".into());
                    }
                    let _ = commands.send(Command::Setting(id, value));
                }
            }
        }
        self.redraw();
    }

    /// Add an image to the next message.
    /// The image shows as an `[Image #N]` token in the input; deleting the
    /// token drops the image.
    pub fn attach(&mut self, image: crate::types::Image, label: &str) {
        let label = sanitize_text(label);
        let id = self.attachments.iter().map(|a| a.id).max().unwrap_or(0) + 1;
        let a = Attachment { id, label, image };
        self.editor.insert_token(&a.token());
        self.hint = Some(format!(
            "Attached {} · /images lists attachments",
            a.token()
        ));
        self.attachments.push(a);
        self.redraw();
    }

    /// Insert pasted text, or attach the image files it names when a terminal
    /// pasted dragged files. A shell or slash command gets the path itself.
    fn paste(&mut self, text: &str) {
        let command = self.editor.text().trim_start().starts_with(['!', '/']);
        match crate::tools::image::dropped(text).filter(|_| !command) {
            Some(images) => {
                for (image, label) in images {
                    self.attach(image, &label);
                }
            }
            None => {
                self.editor.paste(text);
                self.redraw();
            }
        }
    }

    /// Files matching the `@word` at the cursor while the picker is open.
    fn file_matches(&self) -> Option<Vec<super::files::Hit>> {
        let query = self.editor.at_query().filter(|_| !self.files_closed)?;
        let found = super::files::matches(self.files.as_ref()?, &query, 50);
        (!found.is_empty()).then_some(found)
    }

    /// Drop images whose token is no longer in `text`.
    /// `/model` and `/effort` open their menus at once during a turn; what is
    /// chosen applies from the next one.
    fn open_during_turn(&mut self, command: &str) -> bool {
        if !self.is_busy() {
            return false;
        }
        match crate::slash::canonical(command.trim()) {
            "/model" => self.models_request = true,
            "/effort" => self.open_efforts(),
            _ => return false,
        }
        true
    }

    /// The newest queued message comes back first, ahead of the draft.
    fn dequeue_newest(&mut self) {
        if let Some((_, text)) = self.queue.pop() {
            let draft = self.editor.text();
            self.editor.set_text(&if draft.is_empty() {
                text
            } else {
                format!("{text}\n\n{draft}")
            });
            self.save_queue();
        }
    }

    /// Images stay while the input or a queued message has their token.
    fn prune_attachments(&mut self, text: &str) {
        let queue = &self.queue;
        self.attachments.retain(|a| {
            let token = a.token();
            text.contains(&token) || queue.iter().any(|(_, t)| t.contains(&token))
        });
    }

    /// Whether a message sent during a turn brings an image or a skill, which
    /// only the start of a turn can deliver.
    fn needs_own_turn(&self, text: &str) -> bool {
        let image = || {
            self.attachments.iter().any(|a| text.contains(&a.token()))
                || crate::tools::image::names_image(
                    text,
                    &std::env::current_dir().unwrap_or_default(),
                )
        };
        (!is_slash_command(text) && image()) || self.editor.names_skill(text)
    }

    /// Remove an attachment and its token from the input.
    pub fn detach(&mut self, id: usize) -> Option<Attachment> {
        let i = self.attachments.iter().position(|a| a.id == id)?;
        let a = self.attachments.remove(i);
        self.editor.remove_token(&a.token());
        Some(a)
    }

    // ------------------------------------------------------- transcript viewer

    pub fn open_transcript(&mut self) {
        // It takes the whole terminal, which a background screen doesn't have.
        if self.viewer.is_some() || !self.out.on {
            return;
        }
        // Commit what is on screen so the viewer and the scrollback agree.
        self.clear_pane();
        let _ = self.out.flush();
        // Set before entering so a panic in the viewer still leaves the alt screen.
        TRANSCRIPT_ALT_SCREEN.store(true, Ordering::SeqCst);
        // Mouse reporting only while the viewer is open, for the wheel.
        let _ = execute!(
            self.out,
            terminal::EnterAlternateScreen,
            cursor::Hide,
            crossterm::event::EnableMouseCapture
        );
        self.viewer = Some(super::transcript::Viewer::new(
            self.review.as_ref().unwrap_or(&self.log),
            self.width,
            self.height,
        ));
        self.draw_viewer(true);
    }

    /// Show a long approval preview full screen, from its top.
    fn open_review(&mut self, title: &str, text: &str) {
        let mut log = super::transcript::Log::default();
        let (verb, target) = title.split_once(' ').unwrap_or((title, ""));
        log.tool_start(verb, target);
        log.tool_end(text, Some(text), false, None);
        self.review = Some(log);
        self.open_transcript();
        if let Some(v) = &mut self.viewer {
            v.top = 0;
        }
        self.draw_viewer(true);
    }

    /// Leave the viewer and restore the inline UI with anything printed meanwhile.
    pub fn close_transcript(&mut self) {
        self.review = None;
        if self.viewer.take().is_none() {
            return;
        }
        if TRANSCRIPT_ALT_SCREEN.swap(false, Ordering::SeqCst) {
            let _ = execute!(
                self.out,
                crossterm::event::DisableMouseCapture,
                terminal::LeaveAlternateScreen,
                cursor::Show
            );
        } else {
            let _ = execute!(self.out, cursor::Show);
        }
        self.pane_rows = 0;
        self.cursor_row = 0;
        let rows = std::mem::take(&mut self.deferred);
        if rows.is_empty() {
            self.draw_pane();
        } else {
            self.emit(&rows);
        }
    }

    fn draw_viewer(&mut self, force: bool) {
        let Some(v) = &mut self.viewer else { return };
        let log = self.review.as_ref().unwrap_or(&self.log);
        if !v.refresh(log, self.width, self.height) && !force {
            return;
        }
        let frame = v.frame();
        let _ = queue!(self.out, Sync(true), cursor::MoveTo(0, 0));
        for (i, row) in frame.iter().enumerate() {
            let _ = queue!(
                self.out,
                cursor::MoveTo(0, i as u16),
                terminal::Clear(terminal::ClearType::CurrentLine)
            );
            let _ = self.out.write_all(chrome::fold(row).as_bytes());
        }
        let _ = queue!(self.out, Sync(false));
        let _ = self.out.flush();
    }

    /// Use `keys` for the global and editor actions.
    #[cfg(test)]
    fn set_keys(&mut self, keys: Keymap) {
        let keys = Arc::new(keys);
        self.editor.set_keys(keys.clone());
        self.keys = keys;
    }

    fn on_viewer_key(&mut self, key: KeyEvent) {
        let Some(v) = &mut self.viewer else { return };
        // The key that opened the transcript also closes it.
        if self.keys.matches(KeyAction::ExpandTools, &key) && !v.searching() {
            return self.close_transcript();
        }
        match v.on_key(key) {
            super::transcript::Action::Close => self.close_transcript(),
            super::transcript::Action::Stay => self.scrolled_viewer(),
        }
    }

    /// Draw the viewer after it moved; past the top it gets earlier turns.
    fn scrolled_viewer(&mut self) {
        if let Some(v) = self.viewer.as_mut().filter(|_| self.review.is_none()) {
            if v.wants_earlier() {
                let problem = self.log.load_earlier().err();
                v.loaded_earlier(&self.log, problem);
            }
        }
        self.draw_viewer(true);
    }

    fn remember(&mut self, text: &str) {
        self.editor.push_history(text);
        let saving = crate::settings::current().prompt_history && !self.home.as_os_str().is_empty();
        if saving && self.last_prompt.as_deref() != Some(text) {
            if let Err(e) =
                super::history::append(&self.home.join("history"), text, &self.footer.cwd)
            {
                self.hint = Some(format!("could not save prompt history: {e}"));
            }
        }
        self.last_prompt = Some(text.to_string());
    }

    fn on_secret_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter => {
                if let Some(s) = self.secret.take() {
                    let _ = s.reply.send(Some(s.text));
                }
            }
            KeyCode::Esc | KeyCode::Char('c' | 'd') if key.code == KeyCode::Esc || ctrl => {
                if let Some(s) = self.secret.take() {
                    let _ = s.reply.send(None);
                }
            }
            KeyCode::Char('u') if ctrl => self.secret.iter_mut().for_each(|s| s.text.clear()),
            KeyCode::Backspace => {
                self.secret.iter_mut().for_each(|s| {
                    s.text.pop();
                });
            }
            KeyCode::Char(ch) if text_key(key, ch) => {
                self.secret.iter_mut().for_each(|s| s.text.push(ch))
            }
            _ => {}
        }
        self.redraw();
    }

    fn use_model(
        &mut self,
        choice: ModelChoice,
        options: crate::models::ModelArgs,
        commands: &mpsc::UnboundedSender<Command>,
    ) {
        if self.is_busy() {
            self.hint = Some(format!("{} from the next turn", choice.model));
        }
        let _ = commands.send(Command::SetModel(choice, options));
        self.menu = None;
    }

    fn on_menu_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        use super::model_steps::{Action, Steps};
        let Some(m) = &mut self.menu else { return };
        if let Some(steps) = &mut m.steps {
            match steps.on_key(key) {
                Action::None => {}
                Action::Back => m.steps = None,
                Action::Close => self.menu = None,
                Action::Done(options) => {
                    let choice = steps.choice.clone();
                    self.use_model(choice, options, commands);
                }
            }
            return self.redraw();
        }
        let count = m.visible().len();
        match key.code {
            KeyCode::Esc => self.menu = None,
            KeyCode::Up => {
                m.selected = m.selected.checked_sub(1).unwrap_or(count.saturating_sub(1))
            }
            KeyCode::Down => {
                m.selected = if count == 0 {
                    0
                } else {
                    (m.selected + 1) % count
                }
            }
            KeyCode::Tab => {
                m.tab = (m.tab + 1) % m.tabs.len();
                m.selected = 0;
            }
            KeyCode::BackTab => {
                m.tab = (m.tab + m.tabs.len() - 1) % m.tabs.len();
                m.selected = 0;
            }
            KeyCode::Backspace => {
                m.filter.pop();
                m.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(c) = m.visible().get(m.selected).map(|c| (*c).clone()) {
                    let same = c.provider == self.footer.provider && c.model == self.footer.model;
                    let fast = same && self.footer.fast;
                    match Steps::new(c.clone(), self.footer.effort.as_deref(), fast) {
                        Some(steps) => m.steps = Some(steps),
                        None => self.use_model(c, Default::default(), commands),
                    }
                }
            }
            KeyCode::Char('c')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.menu = None
            }
            KeyCode::Char(ch) if text_key(key, ch) => {
                m.filter.push(ch);
                m.selected = 0;
            }
            _ => {}
        }
        self.redraw();
    }

    fn on_key(&mut self, key: KeyEvent, commands: &mpsc::UnboundedSender<Command>) {
        // Ctrl+G aborts a Ctrl+R history search (it restores the draft).
        // Otherwise `reload` asks to reload an installed upgrade.
        let ctrl_g = key.code == KeyCode::Char('g') && key.modifiers == KeyModifiers::CONTROL;
        if self.keys.matches(KeyAction::Reload, &key) && !(ctrl_g && self.editor.searching()) {
            return self.request_upgrade(commands);
        }
        // The instance list opens over an approval or question too: leaving
        // one unanswered is how to get to the others. Ctrl+X with a selection
        // still cuts it.
        if self.keys.matches(KeyAction::Instances, &key)
            && !self.menu_open()
            && !self.editor.searching()
            && (self.waits() || !self.editor.selecting())
        {
            if self.instances.is_some() {
                return self.cancel_instances();
            }
            return self.open_instances();
        }
        let list = self.keys.in_list(key, false);
        if self.instances.is_some() {
            return self.on_instances_key(list);
        }
        if self.approval.is_some() && self.viewer.is_some() {
            // The full-screen review (or transcript) is over the prompt.
            return self.on_viewer_key(key);
        }
        if let Some(mut a) = self.approval.take() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT);
            if a.noting && !ctrl {
                match key.code {
                    KeyCode::Tab | KeyCode::Enter => a.noting = false,
                    KeyCode::Esc => {
                        a.noting = false;
                        a.note.clear();
                    }
                    KeyCode::Backspace => {
                        a.note.pop();
                    }
                    KeyCode::Char(ch) if text_key(key, ch) => a.note.push(ch),
                    _ => {}
                }
                self.approval = Some(a);
                self.redraw();
                return;
            }
            if key.code == KeyCode::Tab {
                a.noting = true;
                self.approval = Some(a);
                self.redraw();
                return;
            }
            if ctrl && key.code == KeyCode::Char('c') {
                // No, and the turn goes on: Esc is the one that stops it.
                let _ = a.reply.send((Approval::No, None));
                return self.redraw();
            }
            if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('d')) {
                if ctrl && key.code == KeyCode::Char('d') && !self.confirm_quit() {
                    self.approval = Some(a);
                    return self.redraw();
                }
                let _ = a.reply.send((Approval::No, None));
                self.interrupt();
                if ctrl && key.code == KeyCode::Char('d') {
                    let _ = commands.send(Command::Exit);
                }
                self.redraw();
                return;
            }
            let choices = approval_choices(&a);
            let n = choices.len();
            let page = MAX_PREVIEW - 1;
            let mut moved = true;
            match key.code {
                KeyCode::Up | KeyCode::Left => {
                    a.selected = Some(a.selected.map_or(n - 1, |i| (i + n - 1) % n))
                }
                KeyCode::Down | KeyCode::Right => {
                    a.selected = Some(a.selected.map_or(0, |i| (i + 1) % n))
                }
                KeyCode::PageUp => a.scroll = a.scroll.saturating_sub(page),
                KeyCode::PageDown => a.scroll = a.scroll.saturating_add(page),
                _ => moved = false,
            }
            if moved {
                self.approval = Some(a);
                return self.redraw();
            }
            let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
            let review = (plain && matches!(key.code, KeyCode::Char('v' | 'V')))
                || (ctrl && key.code == KeyCode::Char('o'))
                || self.keys.matches(KeyAction::ExpandTools, &key);
            if a.review.is_some() && review {
                let (title, text) = (
                    super::render::strip_ansi(&a.title),
                    a.review.clone().unwrap_or_default(),
                );
                self.approval = Some(a);
                return self.open_review(&title, &text);
            }
            let answer = match key.code {
                KeyCode::Char(_) if !plain => None,
                KeyCode::Enter => a.selected.and_then(|i| choices.get(i)).map(|c| c.1),
                KeyCode::Char(d @ '1'..='9') => choices.get(d as usize - '1' as usize).map(|c| c.1),
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(Approval::Yes),
                KeyCode::Char('a') | KeyCode::Char('A') => Some(Approval::Always),
                KeyCode::Char('s') | KeyCode::Char('S') if a.save_rule.is_some() => {
                    Some(Approval::AlwaysSave)
                }
                KeyCode::Char('l') | KeyCode::Char('L') if a.save_rule.is_some() => {
                    Some(Approval::AlwaysSaveLocal)
                }
                KeyCode::Char('n') | KeyCode::Char('N') => Some(Approval::No),
                _ => None,
            };
            match answer {
                Some(ans) => {
                    let note = Some(a.note.trim().to_string()).filter(|n| !n.is_empty());
                    let _ = a.reply.send((ans, note));
                }
                None => self.approval = Some(a),
            }
            self.redraw();
            return;
        }
        if self.secret.is_some() {
            return self.on_secret_key(key);
        }
        if self.viewer.is_some() {
            return self.on_viewer_key(key);
        }
        if self.menu.is_some() {
            return self.on_menu_key(list, commands);
        }
        if self.settings.is_some() {
            return self.on_settings_key(list, commands);
        }
        if self.efforts.is_some() {
            return self.on_efforts_key(list, commands);
        }
        if self.modes.is_some() {
            return self.on_modes_key(list, commands);
        }
        if self.themes.is_some() {
            return self.on_themes_key(list);
        }
        if self.help.is_some() {
            return self.on_help_key(list, commands);
        }
        if self.skills.is_some() {
            return self.on_skills_key(list, commands);
        }
        if self.tools_menu.is_some() {
            return self.on_tools_key(list, commands);
        }
        if self.mcp_menu.is_some() {
            return self.on_mcp_key(list, commands);
        }
        if self.sessions.is_some() {
            return self.on_sessions_key(list, commands);
        }
        if let Some(m) = &mut self.usage {
            if m.on_key(list) {
                self.usage = None;
            }
            return self.redraw();
        }
        if let Some(p) = &mut self.picker {
            if p.on_key(list) {
                self.picker = None;
            }
            return self.redraw();
        }
        if self.question.is_some() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT);
            let interrupt = key.code == KeyCode::Esc
                || (ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')));
            // A typed answer is not thrown away by one key.
            let typed =
                self.question.as_ref().is_some_and(|q| q.menu.is_none()) && !self.editor.is_empty();
            let armed = std::mem::take(&mut self.clear_armed);
            if key.code == KeyCode::Esc && typed {
                if armed {
                    self.editor.set_text("");
                } else {
                    self.clear_armed = true;
                }
                return self.redraw();
            }
            if interrupt {
                if ctrl && key.code == KeyCode::Char('d') && !self.confirm_quit() {
                    return;
                }
                if let Some(q) = self.question.take() {
                    let _ = q.reply.send(None);
                }
                self.interrupt();
                if ctrl && key.code == KeyCode::Char('d') {
                    let _ = commands.send(Command::Exit);
                }
                return self.redraw();
            }
        }
        if let Some(q) = &mut self.question {
            let n = q.options.len().max(1);
            let arrows = self.editor.is_empty() || q.menu.is_some();
            let code = if q.menu.is_some() {
                list.code
            } else {
                key.code
            };
            match code {
                KeyCode::Up if arrows => q.selected = q.selected.checked_sub(1).unwrap_or(n - 1),
                KeyCode::Down if arrows => q.selected = (q.selected + 1) % n,
                KeyCode::Char(d @ '1'..='9')
                    if arrows && (d as usize - '1' as usize) < q.options.len() =>
                {
                    q.selected = d as usize - '1' as usize;
                }
                KeyCode::Enter if key.modifiers.is_empty() => {
                    let q = self.question.take().unwrap();
                    let typed = if q.menu.is_some() {
                        String::new()
                    } else {
                        self.editor.submitted_text()
                    };
                    let answer = if typed.trim().is_empty() {
                        q.options.get(q.selected).cloned()
                    } else {
                        Some(typed)
                    };
                    if q.menu.is_none() {
                        self.editor.set_text("");
                    }
                    let _ = q.reply.send(answer);
                }
                _ if q.menu.is_some() => {}
                _ => {
                    self.editor.handle_key(key, true);
                }
            }
            return self.redraw();
        }
        match self.keys.action(super::keys::Context::Global, &key) {
            Some(KeyAction::ExpandTools) => return self.open_transcript(),
            Some(KeyAction::PasteImage) => {
                self.clipboard_request = true;
                self.hint = Some("Reading the clipboard…".into());
                return self.redraw();
            }
            Some(KeyAction::ModelMenu) => {
                if self.open_during_turn("/model") {
                    return self.redraw();
                }
                let _ = commands.send(Command::Submit("/model".into()));
                return;
            }
            Some(KeyAction::AllSessions) => {
                if self.is_busy() {
                    self.hint = Some("Saved sessions open once this turn ends".into());
                    return self.redraw();
                }
                if !self.editor.is_empty() {
                    self.hint = Some("Send or clear your draft first".into());
                    return self.redraw();
                }
                let _ = commands.send(Command::Submit("/resume all".into()));
                return;
            }
            Some(KeyAction::CycleEffort) => {
                if self.is_busy() && !self.footer.efforts.is_empty() {
                    // The app loop repeats this step once the turn ends.
                    let efforts = &self.footer.efforts;
                    let next = match &self.footer.effort {
                        None => efforts.first(),
                        Some(e) => efforts
                            .iter()
                            .position(|x| x == e)
                            .and_then(|i| efforts.get(i + 1)),
                    }
                    .cloned();
                    let shown = next.as_deref().unwrap_or("auto");
                    self.hint = Some(format!("Effort {shown} from the next turn"));
                    self.footer.effort = next;
                    self.redraw();
                }
                let _ = commands.send(Command::CycleEffort);
                return;
            }
            Some(KeyAction::CyclePermissions) => {
                // Commands wait for the turn to end, so several presses would
                // add up unseen, possibly to full access.
                if self.is_busy() {
                    self.hint = Some("The permission mode can change once this turn ends.".into());
                    return self.redraw();
                }
                let _ = commands.send(Command::CyclePermissionMode);
                return;
            }
            Some(KeyAction::Redraw) => return self.redraw(),
            Some(KeyAction::Suspend) => {
                #[cfg(unix)]
                self.suspend();
                return;
            }
            _ => {}
        }
        // The `@` file picker takes arrows, Tab, Enter and Esc while it shows.
        let searching = self.editor.searching();
        let popup = self.keys.in_list(key, true);
        if let Some(found) = self.file_matches().filter(|_| !searching) {
            let n = found.len();
            match popup.code {
                KeyCode::Up => {
                    self.file_selected = self.file_selected.checked_sub(1).unwrap_or(n - 1);
                    return self.redraw();
                }
                KeyCode::Down => {
                    self.file_selected = (self.file_selected + 1) % n;
                    return self.redraw();
                }
                KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => {
                    let pick = &found[self.file_selected.min(n - 1)];
                    let open = pick.is_folder() && key.code == KeyCode::Tab;
                    self.editor.complete_at(&pick.path, open);
                    self.file_selected = 0;
                    return self.redraw();
                }
                KeyCode::Esc => {
                    self.files_closed = true;
                    return self.redraw();
                }
                _ => {}
            }
        }
        // The slash menu takes arrows and Enter while it is showing.
        let suggestions = if searching {
            Vec::new()
        } else {
            self.editor.suggestions()
        };
        if !suggestions.is_empty() {
            let pick = &suggestions[self.slash_selected.min(suggestions.len() - 1)];
            match popup.code {
                KeyCode::Up => {
                    self.slash_selected = self
                        .slash_selected
                        .checked_sub(1)
                        .unwrap_or(suggestions.len() - 1);
                    self.slash_moved = true;
                    return self.redraw();
                }
                KeyCode::Down => {
                    self.slash_selected = (self.slash_selected + 1) % suggestions.len();
                    self.slash_moved = true;
                    return self.redraw();
                }
                // Right after the space that opened argument completion,
                // Enter still runs what was typed unless an option was picked.
                KeyCode::Enter
                    if key.modifiers.is_empty()
                        && !(pick.arg
                            && self.editor.text().ends_with(' ')
                            && !self.slash_moved) =>
                {
                    let fill = pick.fill.clone();
                    self.slash_selected = 0;
                    self.slash_moved = false;
                    if !pick.run {
                        self.editor.set_text(&format!("{fill} "));
                        return self.redraw();
                    }
                    self.editor.set_text("");
                    self.remember(&fill);
                    if self.instance_command(&fill) || self.open_during_turn(&fill) {
                        return self.redraw();
                    }
                    if self.is_busy() {
                        self.hint = Some(format!("{fill} runs when the current task finishes"));
                        self.queue.push((Queued::FollowUp, fill));
                    } else {
                        let _ = commands.send(Command::Submit(fill));
                    }
                    return self.redraw();
                }
                KeyCode::Tab => {
                    let fill = pick.fill.clone();
                    self.editor.set_text(&format!("{fill} "));
                    self.slash_selected = 0;
                    self.slash_moved = false;
                    return self.redraw();
                }
                KeyCode::Esc => {
                    self.editor.set_text("");
                    self.slash_selected = 0;
                    self.slash_moved = false;
                    return self.redraw();
                }
                _ => {}
            }
        }
        self.slash_moved = false;
        // Down has nowhere to go in an empty input: it opens the list.
        if key.code == KeyCode::Down
            && key.modifiers.is_empty()
            && self.keys.matches(KeyAction::HistoryNext, &key)
            && self.editor.is_empty()
            && !searching
        {
            return self.open_instances();
        }
        let busy = self.is_busy();
        let was_empty = self.editor.is_empty();
        // Up takes a waiting message back before it goes to the history.
        if was_empty
            && !searching
            && !self.queue.is_empty()
            && self.keys.matches(KeyAction::HistoryPrev, &key)
        {
            self.dequeue_newest();
            return self.redraw();
        }
        let gap = self.interrupt_armed.take().map(|at| at.elapsed());
        let again = gap.is_some_and(|gap| gap < INTERRUPT_WINDOW);
        self.hint = None;
        let action = self.editor.handle_key(key, busy);
        // An image lives as long as its token: deleting it drops the image.
        // Browsing history swaps the text without editing it.
        let browsing = matches!(key.code, KeyCode::Up | KeyCode::Down)
            || self.keys.matches(KeyAction::HistoryPrev, &key)
            || self.keys.matches(KeyAction::HistoryNext, &key);
        match &action {
            Action::Submit(text, _) | Action::FollowUp(text, _) => self.prune_attachments(text),
            _ if !browsing && !self.attachments.is_empty() => {
                self.prune_attachments(&self.editor.text())
            }
            _ => {}
        }
        match action {
            Action::None => {}
            Action::Submit(text, pasted) => {
                if pasted && text.trim_start().starts_with('!') {
                    self.editor.set_text(&text);
                    self.hint = Some(
                        "Pasted shell command: press Enter again if you mean to run it".into(),
                    );
                    return self.redraw();
                }
                self.remember(&text);
                if self.instance_command(&text) || self.open_during_turn(&text) {
                    // Done, or asked for in `request`.
                } else if busy {
                    let kind = if self.needs_own_turn(&text) {
                        Queued::NextTurn
                    } else {
                        Queued::Steer
                    };
                    self.queue.push((kind, text));
                    self.save_queue();
                    self.queued.notify_waiters();
                } else {
                    let _ = commands.send(Command::Submit(text));
                }
            }
            Action::FollowUp(text, pasted) => {
                if pasted && text.trim_start().starts_with('!') {
                    self.editor.set_text(&text);
                    self.hint = Some(
                        "Pasted shell command: press Enter again if you mean to queue it".into(),
                    );
                    return self.redraw();
                }
                self.remember(&text);
                if !self.instance_command(&text) {
                    self.queue.push((Queued::FollowUp, text));
                    self.save_queue();
                }
            }
            // One stray Esc must not throw away a turn's work.
            Action::Interrupt if busy && !again => {
                self.interrupt_armed = Some(Instant::now());
                if let Some(key) = self.keys.hint(KeyAction::Interrupt) {
                    self.hint = Some(format!("{key} again to interrupt"));
                }
            }
            Action::Interrupt => {
                if busy {
                    let key = self.keys.hint(KeyAction::Interrupt);
                    let key = key.as_deref().unwrap_or("Esc");
                    crate::diagnostics::key_stop(self.instance, key, gap);
                }
                self.interrupt();
                if !busy && !self.editor.is_empty() {
                    if let Some(key) = self.keys.hint(KeyAction::Interrupt) {
                        self.hint = Some(format!("{key} again to clear"));
                    }
                }
            }
            Action::Copy(text) => {
                self.copy_osc52(&text);
                std::thread::spawn(move || copy_native(&text));
                self.hint = Some("Copied".into());
            }
            Action::CtrlC { exit } => {
                if busy && was_empty {
                    crate::diagnostics::key_stop(self.instance, "Ctrl+C", None);
                    self.interrupt();
                } else if exit && !busy {
                    let _ = commands.send(Command::Exit);
                } else if was_empty && !busy {
                    if let Some(key) = self.keys.hint(KeyAction::Clear) {
                        self.hint = Some(format!("press {key} again to exit"));
                    }
                }
            }
            // As in a shell, end of input never kills a running command.
            Action::Exit if busy => {
                self.hint = Some("Still working: interrupt the turn before exiting".into());
            }
            Action::Exit if !self.confirm_quit() => {}
            Action::Exit => {
                self.interrupt();
                let _ = commands.send(Command::Exit);
            }
            Action::Dequeue if self.queue.is_empty() => self.editor.paragraph(true),
            Action::Dequeue => self.dequeue_newest(),
        }
        if let Some(status) = self.editor.search_status() {
            self.hint = Some(status);
        }
        self.slash_selected = self
            .slash_selected
            .min(self.editor.suggestions().len().saturating_sub(1));
        self.file_selected = 0;
        if self.editor.at_query().is_none() {
            self.files_closed = false;
        } else if self.files.is_none() {
            let cwd = std::env::current_dir().unwrap_or_default();
            self.files = Some(super::files::index(&cwd));
        }
        self.redraw();
    }
}

fn text_key(key: KeyEvent, ch: char) -> bool {
    let mods = key.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    !ch.is_control() && (mods.is_empty() || mods == (KeyModifiers::CONTROL | KeyModifiers::ALT))
}

fn clipboard_bytes(text: &str, windows_clip: bool) -> Vec<u8> {
    if windows_clip {
        std::iter::once(0xfeffu16)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect()
    } else {
        text.as_bytes().to_vec()
    }
}

/// Copy with a native clipboard tool, if one is installed. Blocking; call it
/// without holding the screen lock. Returns the tool used.
pub fn copy_native(text: &str) -> Option<&'static str> {
    let tools: &[(&'static str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip.exe", &[])]
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])]
    } else {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (cmd, args) in tools {
        let Ok(mut child) = std::process::Command::new(cmd)
            .args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&clipboard_bytes(text, *cmd == "clip.exe"));
        }
        if child.wait().is_ok_and(|s| s.success()) {
            return Some(cmd);
        }
    }
    None
}

#[cfg(any(windows, test))]
/// Windows has no bracketed paste: a paste arrives as a burst of key events.
/// Enter or Tab inside a burst (several keys under 10ms apart) is text, not
/// a command. Requiring a streak keeps a real Enter after a brief UI stall.
#[cfg_attr(not(windows), allow(dead_code))]
fn paste_key(
    key: KeyEvent,
    previous: Option<Instant>,
    now: Instant,
    streak: usize,
) -> Option<&'static str> {
    let fast = previous.is_some_and(|t| now.duration_since(t) < Duration::from_millis(10));
    if !fast || streak < 3 || !(key.modifiers - KeyModifiers::CONTROL).is_empty() {
        return None;
    }
    match key.code {
        // A pasted bare LF may arrive as Ctrl+Enter.
        KeyCode::Enter => Some("\n"),
        KeyCode::Tab if key.modifiers.is_empty() => Some("\t"),
        _ => None,
    }
}

/// One read from the terminal. `at` is the instant the bytes were read, before
/// the screen lock. Every event in the batch was already buffered together.
struct InputBatch {
    at: Instant,
    events: Vec<Event>,
}

fn poll_input(wait: Duration) -> io::Result<Option<InputBatch>> {
    if !crossterm::event::poll(wait)? {
        return Ok(None);
    }
    // Before any screen lock: a redraw must not widen the gap between keys.
    let at = Instant::now();
    let mut events = vec![crossterm::event::read()?];
    while crossterm::event::poll(Duration::ZERO)? {
        events.push(crossterm::event::read()?);
    }
    Ok(Some(InputBatch { at, events }))
}

fn drain_input() {
    while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
        if crossterm::event::read().is_err() {
            break;
        }
    }
}

fn shield_open(s: &Screen) -> bool {
    let noting = s.approval.as_ref().is_some_and(|a| a.noting);
    // The instance list has the keys while it covers a prompt.
    s.instances.is_none()
        && ((s.approval.is_some() && !noting && s.viewer.is_none()) || s.question.is_some())
}

fn modal_blocks_editor(s: &Screen) -> bool {
    s.waits() || s.menu_open() || s.instances.is_some()
}

fn insert_untrusted(s: &mut Screen, text: Option<String>) {
    if shield_open(s) {
        s.hint = Some("Input ignored. Press Alt or Ctrl to start recovery.".into());
        s.redraw();
        return;
    }
    let Some(text) = text else {
        return;
    };
    if s.instances.is_some() {
        return;
    }
    if let Some(secret) = &mut s.secret {
        for c in text.chars() {
            if !c.is_control() {
                secret.text.push(c);
            }
        }
        s.redraw();
        return;
    }
    if modal_blocks_editor(s) {
        return;
    }
    if text == "\n" {
        s.hint = Some("Paste is still active. Press Alt or Ctrl to start recovery.".into());
    }
    s.editor.paste(&text);
    s.redraw();
}

/// Show a gate state change that can only appear after a quiet input window.
/// In particular the recovery code did not exist when pasted bytes were chosen.
fn apply_gate_effect(s: &mut Screen, effect: crate::ui::admit::Effect) {
    match effect {
        crate::ui::admit::Effect::ShowRecovery { code } => {
            let code = code.to_uppercase();
            s.hint = Some(format!(
                "Input ignored. Press the recovery letters again: {code}. Then confirm."
            ));
        }
        crate::ui::admit::Effect::Recovered => {
            s.hint = Some("Input restored. Confirm your choice.".into());
        }
    }
    s.redraw();
}

/// Apply one read. Approval and question keys count only through [`admit::Gate`].
fn apply_terminal_input(
    s: &mut Screen,
    gate: &mut crate::ui::admit::Gate,
    batch: &InputBatch,
    commands: &mpsc::UnboundedSender<Command>,
) {
    let pending = batch.events.len().saturating_sub(1);
    let modal = s.modal_gen;
    for ev in &batch.events {
        // The keys now go elsewhere, or a prompt came back into view: what
        // was typed with the key that did it was not meant for that.
        let moved = s.request.is_some() || s.modal_gen != modal;
        if moved && !matches!(ev, Event::Resize(..)) {
            continue;
        }
        let shield = shield_open(s);
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let decision = gate.push(
                    crate::ui::admit::Stamp {
                        at: batch.at,
                        pending,
                    },
                    crate::ui::admit::Incoming::Key(*k),
                    shield,
                );
                match decision {
                    crate::ui::admit::Decision::Paste { text } => insert_untrusted(s, text),
                    crate::ui::admit::Decision::Live(key) => {
                        if s.secret.is_none() {
                            if let Some(text) = crate::record_tape::key_text(&key) {
                                crate::record_tape::input(&text);
                            }
                        }
                        s.on_key(key, commands);
                    }
                    crate::ui::admit::Decision::Hold { .. }
                    | crate::ui::admit::Decision::Recovery { .. }
                    | crate::ui::admit::Decision::Ignore => {}
                }
            }
            Event::Paste(text) => {
                let _ = gate.push(
                    crate::ui::admit::Stamp {
                        at: batch.at,
                        pending,
                    },
                    crate::ui::admit::Incoming::Paste,
                    shield,
                );
                // A paste is meant for the input, not for the list over it.
                if s.instances.is_some() {
                    s.close_instances();
                }
                if let Some(secret) = &mut s.secret {
                    secret.text.push_str(text.trim());
                    s.redraw();
                } else if !modal_blocks_editor(s) {
                    s.paste(text);
                }
            }
            Event::Mouse(m) => {
                use crossterm::event::MouseEventKind;
                let up = match m.kind {
                    MouseEventKind::ScrollUp => true,
                    MouseEventKind::ScrollDown => false,
                    _ => continue,
                };
                if let Some(v) = &mut s.viewer {
                    v.wheel(up);
                    s.scrolled_viewer();
                }
            }
            Event::Resize(w, h) => {
                s.set_size(*w, *h);
                s.reflow();
            }
            _ => {}
        }
    }
}

/// Start what a key asked for that needs the shared screen.
fn note_requests(screen: &Arc<Mutex<Screen>>) {
    let (take, models) = {
        let mut s = lock(screen);
        (
            std::mem::take(&mut s.clipboard_request),
            std::mem::take(&mut s.models_request),
        )
    };
    if models {
        open_models_on(screen);
    }
    if !take {
        return;
    }
    let screen = screen.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(super::clipboard::read_image)
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        let mut s = lock(&screen);
        s.hint = None;
        match result {
            Ok(image) => s.attach(image, "clipboard"),
            Err(e) => s.hint = Some(e),
        }
        s.redraw();
    });
}

fn open_models_on(screen: &Arc<Mutex<Screen>>) {
    let home = {
        let mut s = lock(screen);
        s.open_models();
        s.home.clone()
    };
    let screen = screen.clone();
    tokio::spawn(async move {
        let (choices, warnings) = crate::models::list(&home).await;
        lock(&screen).set_models(choices, warnings);
    });
}

// ---------------------------------------------------------------- lifecycle

/// What the input task last saw: the conversation on screen and its latest
/// prompt. Input read before a change of either answers nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Seen(Id, u64);

/// Take the front screen for one input event, if it still is what the user
/// was looking at when they typed it.
fn still<'a>(front: &'a instances::Front, seen: Seen) -> Option<MutexGuard<'a, Screen>> {
    let s = lock(&front.screen);
    (s.out.on && Seen(front.id, s.modal_gen) == seen).then_some(s)
}

/// Do what a screen asked of the window. A preview returns what is on screen
/// now: the list still has the keys, so none typed meanwhile are dropped.
fn serve(request: Request, front: &instances::Front) -> Option<Seen> {
    match request {
        Request::Switch(id) => instances::switch(id),
        Request::Close(id) => instances::close(id),
        Request::Launch => match instances::launch(None) {
            Ok(id) => instances::switch(id),
            Err(e) => lock(&front.screen).print_error(&e),
        },
        Request::Preview(id, menu) => {
            instances::switch(id);
            let front = instances::front()?;
            let mut s = lock(&front.screen);
            s.open_instances();
            s.instances = Some(menu);
            s.redraw();
            return Some(Seen(front.id, s.modal_gen));
        }
    }
    None
}

/// Read the terminal and hand each key to the conversation on screen.
async fn input_loop() {
    let mut gate = crate::ui::admit::Gate::new();
    let mut seen = Seen(crate::instance::FIRST, 0);
    while let Some(front) = instances::front() {
        let (now, request) = {
            let mut s = lock(&front.screen);
            (Seen(front.id, s.modal_gen), s.request.take())
        };
        if let Some(request) = request {
            if let Some(previewed) = serve(request, &front) {
                seen = previewed;
            }
            continue;
        }
        if now != seen {
            drain_input();
            gate.arm(Instant::now());
            seen = now;
        }
        let batch =
            match tokio::task::spawn_blocking(|| poll_input(Duration::from_millis(20))).await {
                Ok(Ok(batch)) => batch,
                _ => break,
            };
        let Some(batch) = batch else {
            let now = Instant::now();
            // A quiet poll does not end a burst latch. It can only
            // advance the explicit recovery challenge.
            if let Some(effect) = gate.settle(now) {
                if let Some(mut s) = still(&front, seen) {
                    apply_gate_effect(&mut s, effect);
                }
            }
            if gate.held_until().is_some_and(|until| now >= until) {
                if let Some(key) = gate.release(now) {
                    if let Some(mut s) = still(&front, seen) {
                        if s.secret.is_none() {
                            if let Some(text) = crate::record_tape::key_text(&key) {
                                crate::record_tape::input(&text);
                            }
                        }
                        s.on_key(key, &front.commands);
                    }
                }
                note_requests(&front.screen);
            }
            continue;
        };
        // When a prompt appeared, or another conversation came on screen,
        // while this read was in flight, those bytes were typed before it.
        // They are dropped, and the next round arms the gate.
        if let Some(mut s) = still(&front, seen) {
            apply_terminal_input(&mut s, &mut gate, &batch, &front.commands);
        }
        for ev in &batch.events {
            if let Event::Resize(w, h) = ev {
                instances::resized(front.id, *w, *h);
            }
        }
        note_requests(&front.screen);
    }
    // The terminal is gone: nobody is left to answer anything.
    instances::quit();
}

/// Animate the screen that is on the terminal and follow what changes
/// around it.
async fn tick_loop() {
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    let mut shown = 0;
    let mut working = false;
    loop {
        tick.tick().await;
        let Some(front) = instances::front() else {
            continue;
        };
        let changed = instances::changed();
        let mut s = lock(&front.screen);
        let upgrade_changed = s.upgrader.as_ref().is_some_and(|u| u.take_render_dirty());
        if s.busy.is_some() && s.approval.is_none() {
            s.frame += 1;
            s.redraw();
        } else {
            // Subagents may work on while the main agent is idle.
            let before = std::mem::replace(&mut working, crate::subagents::working(s.instance));
            s.frame += usize::from(working);
            let second = working && s.frame.is_multiple_of(12);
            if upgrade_changed || changed != shown || working != before || second {
                s.redraw();
            }
        }
        shown = changed;
    }
}

/// One conversation's side of the interactive UI: its screen and what the
/// user asks of it. Dropping it ends the conversation's place in the window.
pub struct Tui {
    pub screen: Arc<Mutex<Screen>>,
    pub commands: mpsc::UnboundedReceiver<Command>,
    pub id: Id,
    /// The session to resume later, and why the conversation could not go on.
    pub saved: Option<String>,
    pub failed: Option<String>,
}

/// Owns the terminal mode for the interactive session; restores it on drop.
pub struct Terminal {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    enhanced: bool,
}

impl Tui {
    /// Take the terminal, with the first conversation on it.
    pub fn start(
        footer: Footer,
        home: PathBuf,
        commands: Vec<(String, String)>,
    ) -> io::Result<(Self, Terminal)> {
        let history = super::history::load(&home.join("history"), &footer.cwd);
        let crash_home = home.clone();
        let screen = Arc::new(Mutex::new(Screen::new(
            footer,
            Editor::new(history, commands),
            home,
        )));
        terminal::enable_raw_mode()?;
        let mut setup = TerminalSetup::arm();
        // Before anything else reads input: the background query's reply arrives there.
        super::theme::init(&crate::settings::current().theme, true);
        chrome::set_style(&crate::settings::current().ui_style);
        let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
        let mut out = crate::record_tape::stdout();
        execute!(out, crossterm::event::EnableBracketedPaste)?;
        // Save the window title (xterm title stack); Drop restores it.
        let _ = out.write_all(b"\x1b[22;0t");
        if crate::settings::current().startup_scrollback {
            // Scroll the shell output on screen (and the prompt line) into
            // the scrollback, so the session starts at the top.
            if let (Ok((_, row)), Ok((_, h))) = (cursor::position(), terminal::size()) {
                let _ = queue!(out, cursor::MoveTo(0, h.saturating_sub(1)));
                let _ = out.write_all("\n".repeat(row as usize + 1).as_bytes());
                let _ = execute!(out, cursor::MoveTo(0, 0));
            }
        }
        setup.bracketed = true;
        if enhanced {
            execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
            setup.enhanced = true;
            KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        }
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
            let _ = writeln!(
                io::stderr(),
                "{}",
                crate::diagnostics::save_panic(&crash_home, info)
            );
        }));
        let (tx, rx) = mpsc::unbounded_channel();
        let id = crate::instance::FIRST;
        instances::add(id, screen.clone(), tx);
        lock(&screen).redraw();
        let tasks = vec![tokio::spawn(input_loop()), tokio::spawn(tick_loop())];
        setup.disarm();
        let tui = Tui {
            screen,
            commands: rx,
            id,
            saved: None,
            failed: None,
        };
        Ok((tui, Terminal { tasks, enhanced }))
    }

    /// The UI of another conversation: off screen, and with the home and
    /// folder of the one that is on it.
    pub(super) fn another(id: Id) -> Self {
        let (home, cwd) = instances::front()
            .map(|f| {
                let s = lock(&f.screen);
                (s.home.clone(), s.footer.cwd.clone())
            })
            .unwrap_or_default();
        let history = super::history::load(&home.join("history"), &cwd);
        let footer = Footer {
            cwd,
            ..Footer::default()
        };
        let mut screen = Screen::new(footer, Editor::new(history, Vec::new()), home);
        screen.instance = id;
        screen.out.on = false;
        let screen = Arc::new(Mutex::new(screen));
        let (tx, rx) = mpsc::unbounded_channel();
        instances::add(id, screen.clone(), tx);
        Tui {
            screen,
            commands: rx,
            id,
            saved: None,
            failed: None,
        }
    }

    pub fn screen(&self) -> MutexGuard<'_, Screen> {
        lock(&self.screen)
    }

    /// Open the model switcher and fill it in the background.
    pub fn open_models(&self) {
        if super::menu_or_hint(
            "  Pick a model with /model ID|QUERY [effort] [fast|normal]; `nyq models` lists them.",
        ) {
            open_models_on(&self.screen);
        }
    }

    /// Show a menu titled `title` in the input area; the chosen option's
    /// index, or None when it is closed with Esc.
    pub async fn pick(&self, title: &str, prompt: &str, options: &[String]) -> Option<usize> {
        let shown: Vec<String> = options.iter().map(|o| one_line(o, 200)).collect();
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.screen();
            if s.closing {
                return None;
            }
            s.flush_all();
            s.question = Some(PendingQuestion {
                question: sanitize_text(prompt),
                options: shown.clone(),
                selected: 0,
                menu: Some(title.to_string()),
                reply: tx,
            });
            s.open_modal();
            s.redraw();
        }
        let guard = ClearQuestion(Arc::clone(&self.screen));
        let answer = rx.await.ok().flatten();
        drop(guard);
        answer.and_then(|a| shown.iter().position(|o| *o == a))
    }

    /// Show `rows` to choose from; the row's number, or None when closed.
    pub async fn choose(
        &self,
        title: &str,
        action: &'static str,
        rows: Vec<super::picker::Choice>,
    ) -> Option<usize> {
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.screen();
            if s.closing {
                return None;
            }
            s.flush_all();
            s.picker = Some(super::picker::Picker::new(title, action, rows, tx));
            s.redraw();
        }
        rx.await.ok().flatten()
    }

    /// Ask for a secret (an API key) without echoing it; None if cancelled
    /// or empty. The text never reaches the editor, history or transcript.
    pub async fn secret(&self, prompt: &str) -> Option<String> {
        self.prompt_text(prompt, true).await
    }

    /// Visible setup text (provider name, endpoint or model), outside chat history.
    pub async fn input(&self, prompt: &str) -> Option<String> {
        self.prompt_text(prompt, false).await
    }

    async fn prompt_text(&self, prompt: &str, masked: bool) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.screen();
            if s.closing {
                return None;
            }
            s.flush_all();
            s.secret = Some(PendingSecret {
                masked,
                prompt: prompt.to_string(),
                text: String::new(),
                reply: tx,
            });
            s.redraw();
        }
        let answer = rx.await.ok().flatten();
        let mut s = self.screen();
        if s.secret.take().is_some() || answer.is_some() {
            s.redraw();
        }
        answer
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
    }

    /// The `agent::Ui` for one run.
    pub fn ui(&self, cwd: PathBuf) -> TuiUi {
        TuiUi {
            screen: self.screen.clone(),
            cwd,
            note: None,
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        instances::leave(self.id, self.saved.take(), self.failed.take());
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        if let Some(front) = instances::front() {
            let mut s = lock(&front.screen);
            s.close_transcript();
            s.flush_all();
            s.clear_pane();
            let _ = s.out.flush();
        }
        instances::clear();
        {
            let mut out = crate::record_tape::stdout();
            let _ = out.write_all(b"\x1b]0;\x07\x1b[23;0t");
            let _ = out.flush();
        }
        if self.enhanced {
            pop_keyboard_enhancement();
        }
        restore_terminal();
    }
}

/// Restores the terminal if `start` fails after raw mode is on. Disarmed once
/// `Tui` exists, so `Drop` is the only restorer for a live session.
struct TerminalSetup {
    armed: bool,
    bracketed: bool,
    enhanced: bool,
}

impl TerminalSetup {
    fn arm() -> Self {
        Self {
            armed: true,
            bracketed: false,
            enhanced: false,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TerminalSetup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.enhanced {
            pop_keyboard_enhancement();
        }
        if self.bracketed {
            let _ = execute!(
                crate::record_tape::stdout(),
                crossterm::event::DisableBracketedPaste
            );
        }
        let _ = execute!(crate::record_tape::stdout(), cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

/// The viewer is on the alternate screen. The panic hook and `Drop` both restore.
static TRANSCRIPT_ALT_SCREEN: AtomicBool = AtomicBool::new(false);
/// Keyboard enhancement flags were pushed. Pop them once.
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

fn pop_keyboard_enhancement() {
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(crate::record_tape::stdout(), PopKeyboardEnhancementFlags);
    }
}

/// Flags the panic hook should undo, taken so a later `Drop` does not repeat them.
fn take_terminal_fixes() -> (bool, bool) {
    (
        TRANSCRIPT_ALT_SCREEN.swap(false, Ordering::SeqCst),
        KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst),
    )
}

fn restore_terminal() {
    let (alt, enhanced) = take_terminal_fixes();
    let mut out = crate::record_tape::stdout();
    if alt {
        let _ = execute!(
            out,
            crossterm::event::DisableMouseCapture,
            terminal::LeaveAlternateScreen
        );
    }
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, crossterm::event::DisableBracketedPaste, cursor::Show);
    let _ = terminal::disable_raw_mode();
}

// ---------------------------------------------------------------- agent::Ui

/// Clears a pending question if `ask` is cancelled before the user answers.
struct ClearQuestion(Arc<Mutex<Screen>>);

impl Drop for ClearQuestion {
    fn drop(&mut self) {
        let mut s = lock(&self.0);
        if s.question.take().is_some() {
            s.redraw();
        }
    }
}

struct PreparedPreview {
    lines: Vec<String>,
    prewrapped: bool,
    review: String,
}

/// Prepare approval text for display without deleting any input byte invisibly.
/// Long input is cut before escaping, so an escape marker itself is never split;
/// the omission is signposted explicitly.
fn prepare_approval_preview(preview: &str, width: usize) -> PreparedPreview {
    const MAX_PREVIEW_CHARS: usize = 200_000;
    let mut end = preview.len();
    let mut truncated = false;
    if preview.chars().count() > MAX_PREVIEW_CHARS {
        end = preview
            .char_indices()
            .nth(MAX_PREVIEW_CHARS)
            .map(|(i, _)| i)
            .unwrap_or(preview.len());
        truncated = true;
    }
    let shown = &preview[..end];
    let mut body = crate::textsafe::escape_controls(shown);
    if truncated {
        body.push_str("\n… [preview truncated; the rest is omitted from the display]");
    }
    let is_diff = looks_like_diff(&body);
    let (mut lines, prewrapped) = if is_diff {
        // Numbered and condensed diff renderers drop file headers, hunk lines
        // and `\ No newline` markers. Approval text cannot make those lines
        // disappear, so color the complete diff instead of reformatting it.
        let room = width.saturating_sub(2).max(1);
        let lines: Vec<String> = body
            .split('\n')
            .map(|line| {
                let style = if line.starts_with("+++ ") || line.starts_with("--- ") {
                    Style::new().bold()
                } else if line.starts_with('+') {
                    fg(GREEN)
                } else if line.starts_with('-') {
                    fg(RED)
                } else if line.starts_with("@@") {
                    fg(BLUE)
                } else {
                    Style::new()
                };
                format!("  {}", paint(style, &truncate(line, room)))
            })
            .collect();
        (lines, true)
    } else {
        (body.split('\n').map(str::to_string).collect(), false)
    };
    if crate::textsafe::has_controls(shown) {
        lines.insert(0, CONTROL_WARNING.to_string());
        body = format!("{CONTROL_WARNING}\n{body}");
    }
    PreparedPreview {
        lines,
        prewrapped,
        review: body,
    }
}

/// Show the approval pane on `screen` and wait for the answer and any note
/// the user typed. `origin` names who asks when it isn't the main agent
/// (shown above the title).
async fn approve_on(
    screen: &Arc<Mutex<Screen>>,
    origin: Option<&str>,
    req: &ApprovalRequest<'_>,
) -> (Approval, Option<String>) {
    let (tool, summary, preview) = (req.tool, req.summary, req.preview);
    let approving = Arc::clone(&lock(screen).approving);
    let _one = approving.lock().await;
    let (tx, rx) = oneshot::channel();
    {
        let mut s = lock(screen);
        if s.closing {
            return (Approval::No, None);
        }
        s.flush_live();
        let w = s.width;
        let faithful_summary = crate::textsafe::escape_controls(summary);
        let (verb, target) = describe_tool(tool, &faithful_summary);
        let title = format!(
            "{} {}",
            paint(fg(BRIGHT), &verb),
            paint(
                fg(GRAY),
                &one_line(&target, w.saturating_sub(verb.len() + 3).max(1))
            )
        );
        let mut lines = Vec::new();
        let mut prewrapped = false;
        let mut review = None;
        if let Some(p) = preview {
            let prepared = prepare_approval_preview(p, w);
            lines = prepared.lines;
            prewrapped = prepared.prewrapped;
            review = Some(prepared.review);
        } else if tool == "bash" || tool == "web_fetch" {
            lines = faithful_summary.split('\n').map(str::to_string).collect();
            if crate::textsafe::has_controls(summary) {
                lines.insert(0, CONTROL_WARNING.to_string());
            }
        }
        if lines.len() > 500 {
            lines.truncate(500);
            lines.push("… [preview truncated]".into());
        }
        let origin = origin.map(|o| {
            let o = match o.split_once(": ") {
                Some((who, what)) => format!("{who} · {what}"),
                None => o.to_string(),
            };
            one_line(&crate::textsafe::escape_controls(&o), 200)
        });
        crate::notify::notify(&crate::notify::Event::Attention(&format!(
            "{}Approve: {verb} {}",
            s.who(),
            one_line(&target, 80)
        )));
        let review = review.filter(|_| lines.len() > MAX_PREVIEW);
        s.approval = Some(PendingApproval {
            title,
            lines,
            prewrapped,
            scroll: 0,
            rule: req
                .rule
                .as_deref()
                .map(|r| one_line(&crate::textsafe::escape_controls(r), 300)),
            save_rule: req
                .save_rule
                .as_deref()
                .map(|r| one_line(&crate::textsafe::escape_controls(r), 300)),
            trust_session: req.trust_session,
            origin,
            note: String::new(),
            noting: false,
            selected: None,
            review,
            reply: tx,
        });
        s.open_modal();
        s.redraw();
    }
    let guard = ClearApproval(Arc::clone(screen));
    let answer = rx.await.unwrap_or((Approval::No, None));
    drop(guard);
    answer
}

/// Asks on the screen directly, so it works while the main turn is blocked
/// inside a tool (a subagent) and holds the `&mut Ui`.
struct TuiApprover {
    screen: Arc<Mutex<Screen>>,
}

#[async_trait::async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, origin: &str, req: &ApprovalRequest<'_>) -> Approval {
        approve_on(&self.screen, Some(origin), req).await.0
    }
    async fn approve_noted(
        &self,
        origin: &str,
        req: &ApprovalRequest<'_>,
    ) -> (Approval, Option<String>) {
        approve_on(&self.screen, Some(origin), req).await
    }
}

/// Clears a pending approval if the prompt is dropped before the user answers.
struct ClearApproval(Arc<Mutex<Screen>>);

impl Drop for ClearApproval {
    fn drop(&mut self) {
        let mut s = lock(&self.0);
        if s.approval.take().is_some() {
            s.redraw();
        }
    }
}

struct TuiSteering(Arc<Mutex<Screen>>);

#[async_trait::async_trait]
impl Steering for TuiSteering {
    async fn waiting(&self) {
        let queued = Arc::clone(&lock(&self.0).queued);
        loop {
            // Listen before looking, so a message sent in between counts.
            let woken = queued.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if steers(&lock(&self.0).queue) {
                return;
            }
            woken.await;
        }
    }
}

pub struct TuiUi {
    screen: Arc<Mutex<Screen>>,
    cwd: PathBuf,
    /// The note attached to the last approval answer.
    note: Option<String>,
}

impl TuiUi {
    fn s(&self) -> MutexGuard<'_, Screen> {
        lock(&self.screen)
    }

    fn deliver(&self, text: String) -> Item {
        self.s().print_user(&text);
        match crate::tools::image::user_message(&text, &self.cwd) {
            Ok((item, _)) => item,
            Err(_) => Item::user(text),
        }
    }
}

#[async_trait::async_trait]
impl Ui for TuiUi {
    fn stream(&mut self, event: &StreamEvent) {
        let mut s = self.s();
        match event {
            StreamEvent::Text(t) => s.stream(Block::Text, t),
            StreamEvent::Reasoning(t) => s.stream(Block::Reasoning, t),
            StreamEvent::ToolCallStart { name, .. } => {
                s.flush_live();
                s.set_label(&format!(
                    "Preparing {}",
                    one_line(&name.replace('_', " "), 80)
                ));
                s.redraw();
            }
            StreamEvent::RetryCause(_) => {}
            // Shown until output arrives (which starts a new block and label).
            StreamEvent::Retrying(status) | StreamEvent::RetryStatus(status) => {
                s.flush_live();
                s.set_label(status);
                s.redraw();
            }
        }
    }

    fn end_message(&mut self) {
        let mut s = self.s();
        s.log.end_message();
        s.flush_live();
        s.set_label("Working");
        s.redraw();
    }

    fn tool_start(&mut self, tool: &str, summary: &str) {
        self.s().tool_start(tool, summary);
    }

    fn tool_end(&mut self, tool: &str, output: &ToolOutput) {
        let mut s = self.s();
        // A denied call never started; show it as a failed row.
        if !s.tools.iter().any(|t| t.status == Status::Running) {
            s.tool_start(tool, "");
        }
        s.tool_end(output);
    }

    async fn approve(&mut self, req: &ApprovalRequest<'_>) -> Approval {
        let (answer, note) = approve_on(&self.screen, None, req).await;
        self.note = note;
        if answer == Approval::No {
            // The loop reports the denial through tool_end.
            self.s().tool_start(req.tool, req.summary);
        }
        answer
    }

    fn approval_note(&mut self) -> Option<String> {
        self.note.take()
    }

    fn approver(&self) -> Option<Arc<dyn Approver>> {
        Some(Arc::new(TuiApprover {
            screen: Arc::clone(&self.screen),
        }))
    }

    fn usage(&mut self, usage: &Usage) {
        let mut s = self.s();
        s.footer.usage.input_tokens += usage.input_tokens;
        s.footer.usage.output_tokens += usage.output_tokens;
        s.footer.usage.cached_tokens += usage.cached_tokens;
        s.turn_tokens.0 += usage.input_tokens;
        s.turn_tokens.1 += usage.output_tokens;
        s.footer.context_tokens = usage.input_tokens + usage.output_tokens;
        s.redraw();
    }

    fn notice(&mut self, msg: &str) {
        self.s().print_info(&format!("  {msg}"), fg(GRAY));
    }

    fn compacting(&mut self, percent: Option<u8>) {
        self.s().set_compacting(percent);
    }

    fn compacted(&mut self, took: Duration) {
        let mut s = self.s();
        s.set_compacting(None);
        s.print_info(
            &format!("  {}", crate::agent::compacted_line(took)),
            fg(GRAY),
        );
    }

    async fn ask(&mut self, question: &str, options: &[String]) -> Option<String> {
        ask_on(&self.screen, question, options).await
    }

    /// The user watches, and can interrupt.
    fn patience(&self) -> crate::provider::Patience {
        crate::provider::Patience::Forever
    }

    fn steering(&self) -> Option<Arc<dyn Steering>> {
        Some(Arc::new(TuiSteering(Arc::clone(&self.screen))))
    }

    fn next_turn_waits(&self) -> bool {
        next_turn_waits(&self.s().queue)
    }

    fn reports_start_turns(&self) -> bool {
        true
    }

    fn take_steering(&mut self) -> Vec<Item> {
        let steer = {
            let mut s = self.s();
            let texts = take_steer_texts(&mut s.queue);
            s.save_queue();
            texts
        };
        steer.into_iter().map(|t| self.deliver(t)).collect()
    }

    fn take_follow_up(&mut self) -> Option<Item> {
        let text = {
            let mut s = self.s();
            let text = take_follow_up_text(&mut s.queue)?;
            s.save_queue();
            text
        };
        Some(self.deliver(text))
    }
}

/// Ask on the interactive screen, if there is one: `None` when no terminal
/// is attached (print mode, ACP), else the answer (`None` inside if skipped).
/// Works while the agent loop is blocked inside a tool (MCP elicitation).
pub async fn ask_active(question: &str, options: &[String]) -> Option<Option<String>> {
    let screen = active()?;
    Some(ask_on(&screen, question, options).await)
}

/// Show `text` on the running tool's row and in the busy label (MCP progress).
pub fn tool_progress(text: &str) {
    let Some(screen) = active() else { return };
    let mut s = lock(&screen);
    let text = one_line(&sanitize_text(text), 80);
    let Some(t) = s
        .tools
        .iter_mut()
        .rev()
        .find(|t| t.status == Status::Running)
    else {
        return;
    };
    t.note = text.clone();
    let label = format!("Running {} · {text}", t.tool.replace('_', " "));
    s.set_label(&label);
    s.redraw();
}

async fn ask_on(screen: &Arc<Mutex<Screen>>, question: &str, options: &[String]) -> Option<String> {
    let (tx, rx) = oneshot::channel();
    {
        let mut s = lock(screen);
        if s.closing {
            return None;
        }
        s.flush_all();
        crate::notify::notify(&crate::notify::Event::Attention(&format!(
            "{}Question: {}",
            s.who(),
            one_line(question, 120)
        )));
        s.question = Some(PendingQuestion {
            question: sanitize_text(question),
            options: options.iter().map(|o| one_line(o, 200)).collect(),
            selected: 0,
            menu: None,
            reply: tx,
        });
        s.open_modal();
        s.redraw();
    }
    // Dropped on cancel: clear the pane so the next key isn't answered into a closed channel.
    let guard = ClearQuestion(Arc::clone(screen));
    let answer = rx.await.ok().flatten();
    drop(guard);
    let mut s = lock(screen);
    let shown = answer.clone().unwrap_or_else(|| "(skipped)".into());
    s.print_info(
        &format!(
            "{} {}\n  {}",
            paint(fg(BRIGHT), "?"),
            paint(fg(MID), question),
            paint(fg(GRAY), &shown)
        ),
        Style::new(),
    );
    answer
}

/// A slash command is a barrier: a later follow-up does not run before it.
fn take_follow_up_text(queue: &mut Vec<(Queued, String)>) -> Option<String> {
    let (kind, text) = queue.first()?;
    if *kind != Queued::FollowUp || is_slash_command(text) {
        return None;
    }
    Some(queue.remove(0).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synchronized_updates_can_be_turned_off() {
        assert!(sync_wanted(None) && sync_wanted(Some("on")));
        assert!(!sync_wanted(Some("off")) && !sync_wanted(Some("0")));
    }
    use std::future::Future;

    #[test]
    fn panic_restore_takes_alt_screen_and_keyboard_flags_once() {
        TRANSCRIPT_ALT_SCREEN.store(true, Ordering::SeqCst);
        KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
        assert_eq!(take_terminal_fixes(), (true, true));
        assert_eq!(take_terminal_fixes(), (false, false));
    }

    fn armed(s: &mut Screen, gate: &mut crate::ui::admit::Gate, at: Instant) {
        s.open_modal();
        gate.arm(at);
    }

    fn feed_keys(
        s: &mut Screen,
        gate: &mut crate::ui::admit::Gate,
        at: Instant,
        events: Vec<Event>,
        commands: &mpsc::UnboundedSender<Command>,
    ) {
        apply_terminal_input(s, gate, &InputBatch { at, events }, commands);
    }

    #[test]
    fn no_bracketed_paste_burst_does_not_approve() {
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        let keys = ['y', 'e', 's']
            .into_iter()
            .map(|c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)))
            .collect();
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(5),
            keys,
            &commands,
        );
        assert!(
            rx.try_recv().is_err(),
            "a burst approved without bracketed paste"
        );
        assert!(s.approval.is_some());
        assert_eq!(
            s.hint.as_deref(),
            Some("Input ignored. Press Alt or Ctrl to start recovery.")
        );
        assert!(gate.release(base + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn a_paste_split_by_a_gap_does_not_approve() {
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        let burst = ['r', 'm', '\n']
            .into_iter()
            .map(|c| {
                let code = if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
            })
            .collect();
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(5),
            burst,
            &commands,
        );
        let gap = base + Duration::from_millis(5) + crate::ui::admit::DELIBERATE_HOLD;
        gate.settle(gap);
        feed_keys(
            &mut s,
            &mut gate,
            gap + Duration::from_millis(30),
            vec![Event::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            ))],
            &commands,
        );
        assert!(
            rx.try_recv().is_err(),
            "a y split off a paste by a gap approved"
        );
        assert!(s.approval.is_some());
        assert!(gate
            .release(gap + crate::ui::admit::DELIBERATE_HOLD)
            .is_none());
    }

    #[test]
    fn windows_burst_does_not_approve() {
        // The same path runs on Windows, which never emits bracketed paste.
        // The old filter rewrote Enter and Tab only, and skipped it while an
        // approval was open, so a pasted `y` was the approval key.
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(5),
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ],
            &commands,
        );
        assert!(rx.try_recv().is_err(), "a windows burst approved");
        assert!(s.approval.is_some());
    }

    #[test]
    fn slow_drip_does_not_approve() {
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        for (i, c) in ['y', 'e', 's'].into_iter().enumerate() {
            feed_keys(
                &mut s,
                &mut gate,
                base + Duration::from_millis(30 + i as u64 * 80),
                vec![Event::Key(KeyEvent::new(
                    KeyCode::Char(c),
                    KeyModifiers::NONE,
                ))],
                &commands,
            );
        }
        assert!(rx.try_recv().is_err(), "a slow drip approved");
        assert!(gate
            .release(base + Duration::from_millis(30 + 160 + 400))
            .is_none());
        assert!(s.approval.is_some());
    }

    #[test]
    fn embedded_paste_end_gap_does_not_approve() {
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(1),
            vec![Event::Paste("echo hi".into())],
            &commands,
        );
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(501),
            vec![Event::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            ))],
            &commands,
        );
        assert!(
            rx.try_recv().is_err(),
            "a gap after an embedded paste-end approved"
        );
        assert!(s.approval.is_some());
        assert!(gate.release(base + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn read_time_not_lock_time_keeps_a_burst() {
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(10),
            vec![Event::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            ))],
            &commands,
        );
        std::thread::sleep(Duration::from_millis(40));
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(11),
            vec![Event::Key(KeyEvent::new(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
            ))],
            &commands,
        );
        assert!(
            rx.try_recv().is_err(),
            "handling delay was treated as a gap"
        );
        assert!(s.approval.is_some());
    }

    #[test]
    fn a_lone_key_after_the_prompt_approves() {
        let mut s = screen();
        let mut gate = crate::ui::admit::Gate::new();
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        let base = Instant::now();
        armed(&mut s, &mut gate, base);
        let (commands, _rx) = mpsc::unbounded_channel();
        feed_keys(
            &mut s,
            &mut gate,
            base + Duration::from_millis(25),
            vec![Event::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            ))],
            &commands,
        );
        assert!(rx.try_recv().is_err(), "the key approved before the hold");
        let key = gate
            .release(base + Duration::from_millis(25) + crate::ui::admit::DELIBERATE_HOLD)
            .expect("a lone key is deliberate");
        s.on_key(key, &commands);
        assert_eq!(rx.try_recv().unwrap().0, Approval::Yes);
    }

    #[test]
    fn pasted_shell_escape_requires_a_second_deliberate_enter() {
        let mut s = screen();
        let (commands, mut rx) = mpsc::unbounded_channel();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        s.editor.paste("!echo pasted");
        s.on_key(enter, &commands);
        assert!(rx.try_recv().is_err(), "pasted shell escape ran at once");
        assert_eq!(s.editor.text(), "!echo pasted");
        assert!(s
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("press Enter again")));
        s.on_key(enter, &commands);
        assert!(matches!(rx.try_recv().unwrap(), Command::Submit(line) if line == "!echo pasted"));
    }

    #[test]
    fn windows_input_and_clipboard() {
        let now = Instant::now();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            paste_key(enter, Some(now), now + Duration::from_millis(1), 5),
            Some("\n")
        );
        assert_eq!(
            paste_key(tab, Some(now), now + Duration::from_millis(1), 5),
            Some("\t")
        );
        assert_eq!(
            paste_key(enter, Some(now), now + Duration::from_millis(50), 5),
            None
        );
        assert_eq!(paste_key(enter, None, now, 5), None);
        // A couple of keys released together after a stall are not a paste.
        assert_eq!(
            paste_key(enter, Some(now), now + Duration::from_millis(1), 1),
            None
        );
        let mut editor = Editor::default();
        for (i, c) in "a\\\nb\n".chars().enumerate() {
            let key = KeyEvent::new(
                if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                },
                KeyModifiers::NONE,
            );
            let time = now + Duration::from_millis(i as u64);
            if let Some(text) = paste_key(key, Some(now), time, 3) {
                editor.paste(text);
            } else {
                assert_eq!(editor.handle_key(key, true), Action::None);
            }
        }
        assert_eq!(editor.text(), "a\\\nb\n");
        assert_eq!(
            editor.handle_key(enter, true),
            Action::Submit("a\\\nb\n".into(), true)
        );
        assert!(text_key(
            KeyEvent::new(
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            ),
            '@'
        ));
        let bytes = clipboard_bytes("€🙂", true);
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect();
        assert_eq!(units[0], 0xfeff);
        assert_eq!(String::from_utf16(&units[1..]).unwrap(), "€🙂");
    }

    #[test]
    fn widths_and_wrapping() {
        assert_eq!(visible_width("\x1b[1mab\x1b[0m界"), 4);
        assert_eq!(truncate("ab界c", 3), "ab…");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(wrap("abcdef", 4), vec!["abcd", "ef"]);
        assert_eq!(wrap("", 4), vec![""]);
        assert_eq!(wrap("a\nb", 10), vec!["a".to_string(), "b".into()]);
        assert_eq!(wrap("a\nb", 1).len(), 2);
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(14_000), "14k");
        assert_eq!(tokens(1_400), "1.4k");
    }

    #[test]
    fn approval_preview_shows_control_bytes_without_swallowing_lines() {
        let prepared = prepare_approval_preview("echo hi\n\u{1b}]rm -rf x", 80);
        assert_eq!(prepared.lines[0], CONTROL_WARNING);
        assert!(
            prepared.lines.iter().any(|line| line == "\\x1b]rm -rf x"),
            "{:?}",
            prepared.lines
        );
        assert!(prepared.lines.iter().any(|line| line == "echo hi"));
        assert!(prepared.review.contains("\\x1b]rm -rf x"));

        let prepared =
            prepare_approval_preview("echo hi\n\u{1b}]unterminated osc\nrm -rf x\necho after", 80);
        for line in [
            "echo hi",
            "\\x1b]unterminated osc",
            "rm -rf x",
            "echo after",
        ] {
            assert!(
                prepared.lines.iter().any(|l| l == line),
                "missing {line:?}: {:?}",
                prepared.lines
            );
        }
    }

    #[test]
    fn approval_preview_shows_unicode_format_characters() {
        let prepared = prepare_approval_preview("cat safe\u{202e}txt\u{200b}", 80);
        assert_eq!(prepared.lines[0], CONTROL_WARNING);
        assert!(
            prepared
                .lines
                .iter()
                .any(|line| line == "cat safe<U+202E>txt<U+200B>"),
            "{:?}",
            prepared.lines
        );

        let diff = "--- a/x\u{202e}\n+++ b/x\u{200b}\n@@ -1 +1 @@\n-a\n+b";
        let prepared = prepare_approval_preview(diff, 100);
        let plain = prepared
            .lines
            .iter()
            .map(|line| super::super::render::strip_ansi(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("--- a/x<U+202E>"), "{plain}");
        assert!(plain.contains("+++ b/x<U+200B>"), "{plain}");
    }

    #[test]
    fn approval_diff_preview_keeps_headers_hunks_and_markers() {
        let diff = "--- a/x\n+++ b/x\n@@ -1 +1 @@ fn\n-old\n+new\n\\ No newline at end of file";
        let prepared = prepare_approval_preview(diff, 100);
        let plain: Vec<String> = prepared
            .lines
            .iter()
            .map(|line| {
                super::super::render::strip_ansi(line)
                    .trim_start()
                    .to_string()
            })
            .collect();
        for line in diff.lines() {
            assert!(plain.iter().any(|l| l == line), "missing {line}: {plain:?}");
        }
        assert!(prepared.prewrapped);
    }

    #[test]
    fn approval_preview_makes_every_control_byte_visible() {
        let prepared = prepare_approval_preview("a\tb\rc\u{7}d\u{1b}[31me\n", 80);
        let body = prepared.lines.join("\n");
        for escaped in ["\\x09", "\\x0d", "\\x07", "\\x1b[31m"] {
            assert!(body.contains(escaped), "missing {escaped}: {body}");
        }
        assert!(!body.contains('\u{1b}'), "{body}");
        assert_eq!(prepared.lines.last().map(String::as_str), Some(""));
    }

    #[test]
    fn thinking_collapses_to_one_line() {
        assert_eq!(
            thinking_summary("**Planning**\n\nstep one", 3, 80),
            "• Thought for 3s · Planning"
        );
        assert_eq!(thinking_summary("", 0, 80), "• Thought");
        assert!(visible_width(&thinking_summary(&"x".repeat(200), 1, 40)) <= 40);
    }

    #[test]
    fn tool_rows_read_naturally() {
        assert_eq!(
            describe_tool("read_file", "src/main.rs"),
            ("Read".into(), "src/main.rs".into())
        );
        assert_eq!(
            describe_tool("bash", "cargo test"),
            ("Ran".into(), "cargo test".into())
        );
        assert_eq!(describe_tool("mcp__wiki__ask", "{}").0, "Called");
        assert!(describe_tool("mcp__wiki__ask", "{}")
            .1
            .starts_with("mcp__wiki__ask"));
        assert_eq!(
            diff_stat("--- a/x\n+++ b/x\n@@\n-old\n+new\n+more\n"),
            "+2 / -1"
        );
        assert_eq!(tool_kind("grep"), "read");
    }

    #[test]
    fn spread_aligns_right() {
        assert_eq!(spread("ab", "cd", 8), "ab    cd");
        assert_eq!(spread("abcdef", "cd", 8), "abcdef");
    }

    fn screen() -> Screen {
        let mut s = Screen::new(
            Footer::default(),
            Editor::new(Vec::new(), Vec::new()),
            PathBuf::new(),
        );
        s.width = 40;
        s
    }

    type Open = (
        Id,
        Arc<Mutex<Screen>>,
        mpsc::UnboundedReceiver<Command>,
        CancellationToken,
    );

    /// Conversations open in one window, the first on screen. The roster is
    /// one per process, so these tests take turns.
    struct Window {
        open: Vec<Open>,
        gate: crate::ui::admit::Gate,
        _turn: MutexGuard<'static, ()>,
    }

    impl Window {
        fn new(n: u32) -> Self {
            static TURN: Mutex<()> = Mutex::new(());
            let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
            instances::clear();
            let open = (0..n)
                .map(|i| {
                    let id = Id(100 + i);
                    let mut s = screen();
                    s.instance = id;
                    s.width = 100;
                    s.out.on = i == 0;
                    let s = Arc::new(Mutex::new(s));
                    let (tx, rx) = mpsc::unbounded_channel();
                    instances::add(id, s.clone(), tx);
                    let cancel = CancellationToken::new();
                    (id, s, rx, cancel)
                })
                .collect();
            Self {
                open,
                gate: crate::ui::admit::Gate::new(),
                _turn: turn,
            }
        }

        fn s(&self, i: usize) -> MutexGuard<'_, Screen> {
            lock(&self.open[i].1)
        }

        /// A turn of `i` that asks whether it may run `summary`.
        fn ask(
            &self,
            i: usize,
            summary: &'static str,
        ) -> tokio::task::JoinHandle<(Approval, Option<String>)> {
            let (_, screen, _, cancel) = &self.open[i];
            lock(screen).set_busy(Some("Working"), Some(cancel.clone()));
            let screen = screen.clone();
            tokio::spawn(async move {
                let req = ApprovalRequest {
                    tool: "bash",
                    summary,
                    preview: None,
                    rule: Some("touch".into()),
                    save_rule: None,
                    needs_person: false,
                    trust_session: false,
                };
                approve_on(&screen, None, &req).await
            })
        }

        /// One read from the terminal, handled as the input task does.
        fn read(&mut self, at: Instant, events: Vec<Event>) {
            let front = instances::front().unwrap();
            let seen = Seen(front.id, lock(&front.screen).modal_gen);
            let mut s = still(&front, seen).unwrap();
            apply_terminal_input(
                &mut s,
                &mut self.gate,
                &InputBatch { at, events },
                &front.commands,
            );
            let request = s.request.take();
            let after = s.modal_gen;
            drop(s);
            let asked = request.is_some();
            let previewed = request.and_then(|r| serve(r, &front)).is_some();
            if (asked && !previewed) || Seen(front.id, after) != seen {
                self.gate.arm(at);
            }
        }

        fn front(&self) -> Id {
            instances::front().unwrap().id
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            instances::clear();
        }
    }

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(ch: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
    }

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it never happened");
    }

    #[tokio::test]
    async fn keys_typed_for_one_conversation_never_answer_another() {
        let mut w = Window::new(2);
        let first = w.ask(0, "touch one");
        let second = w.ask(1, "touch two");
        until(|| w.s(0).approval.is_some() && w.s(1).approval.is_some()).await;
        // The one in the background shows as waiting.
        let text = super::super::render::strip_ansi(&w.s(0).pane().0.join("\n"));
        assert!(text.contains("nyq 101 waits for approval"), "{text}");
        assert!(
            text.contains("touch one") && !text.contains("touch two"),
            "{text}"
        );

        let base = Instant::now();
        let at = |ms: u64| base + Duration::from_millis(ms);
        w.gate.arm(base);
        // The list opens over the approval and answers nothing.
        w.read(at(100), vec![ctrl('x')]);
        assert!(w.s(0).instances.is_some());
        assert!(w.s(0).approval.is_some());
        // Down shows the other one under the list, which keeps the keys.
        w.read(at(600), vec![press(KeyCode::Down)]);
        assert_eq!(w.front(), Id(101));
        assert!(w.s(0).instances.is_none() && w.s(1).instances.is_some());
        assert!(w.s(1).approval.is_some());
        // Keys read together with the one that switches are dropped.
        w.read(at(1200), vec![press(KeyCode::Enter)]);
        assert_eq!(w.front(), Id(101));
        assert!(!w.s(0).out.on && w.s(1).out.on);
        // A burst right after the switch is no answer either.
        w.read(
            at(1201),
            vec![press(KeyCode::Char('y')), press(KeyCode::Char('y'))],
        );
        assert!(w.gate.release(at(5000)).is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!first.is_finished() && !second.is_finished());

        // A deliberate key answers the conversation on screen, only that one.
        w.gate.arm(at(6000));
        w.read(at(6500), vec![press(KeyCode::Char('y'))]);
        let key = w.gate.release(at(7000)).expect("held, then delivered");
        let (tx, _rx) = mpsc::unbounded_channel();
        w.s(1).on_key(key, &tx);
        assert_eq!(second.await.unwrap().0, Approval::Yes);
        assert!(!first.is_finished());
        assert!(w.s(0).approval.is_some(), "still waits for its own answer");
        first.abort();
    }

    #[tokio::test]
    async fn a_subagents_approval_outlives_the_turn_and_is_not_replaced() {
        let w = Window::new(1);
        let screen = w.open[0].1.clone();
        let child = tokio::spawn(async move {
            let req = ApprovalRequest {
                tool: "bash",
                summary: "touch child",
                preview: None,
                rule: None,
                save_rule: None,
                needs_person: false,
                trust_session: false,
            };
            approve_on(&screen, Some("subagent kid"), &req).await
        });
        until(|| w.s(0).approval.is_some()).await;
        w.s(0).set_busy(None, None);
        assert!(w.s(0).approval.is_some(), "the turn's end is no answer");

        let main = w.ask(0, "touch main");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!child.is_finished(), "nor is another request");
        let (tx, _rx) = mpsc::unbounded_channel();
        let yes = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        w.s(0).on_key(yes, &tx);
        assert_eq!(child.await.unwrap().0, Approval::Yes);
        until(|| w.s(0).approval.is_some()).await;
        assert!(!main.is_finished());
        // The main agent's own ends with its turn.
        w.s(0).set_busy(None, None);
        assert_eq!(main.await.unwrap().0, Approval::No);
    }

    #[tokio::test]
    async fn input_read_before_a_switch_goes_nowhere() {
        let w = Window::new(2);
        let front = instances::front().unwrap();
        let seen = Seen(front.id, w.s(0).modal_gen);
        assert!(still(&front, seen).is_some());
        let asked = w.ask(1, "touch two");
        until(|| w.s(1).approval.is_some()).await;
        instances::switch(Id(101));
        assert!(still(&front, seen).is_none(), "the old screen is off");
        // A prompt that is revealed counts as new: what was typed is dropped.
        let gen = w.s(1).modal_gen;
        instances::switch(Id(100));
        instances::switch(Id(101));
        assert_ne!(w.s(1).modal_gen, gen);
        asked.abort();
    }

    #[test]
    fn a_background_screen_keeps_its_output_to_itself() {
        let w = Window::new(2);
        w.s(1).print_markdown("from the second");
        w.s(1).open_transcript();
        assert!(w.s(1).viewer.is_none(), "it can't take the terminal");
        assert_eq!(w.s(1).missed, 1);
        assert_eq!(w.s(1).pane_rows, 0);
        let printed = |i: usize| w.s(i).recent.iter().any(|r| r.contains("from the second"));
        assert!(!printed(0) && printed(1));
        instances::switch(Id(101));
        assert_eq!(w.s(1).missed, 0);
        assert!(w.s(1).pane_rows > 0 && w.s(0).pane_rows == 0);
        assert!(!printed(0));
    }

    #[tokio::test]
    async fn closing_one_refuses_its_approval_and_leaves_the_others() {
        let mut w = Window::new(3);
        let first = w.ask(0, "touch one");
        let second = w.ask(1, "touch two");
        until(|| w.s(0).approval.is_some() && w.s(1).approval.is_some()).await;
        w.s(0).queue.push((Queued::Steer, "more".into()));
        instances::close(Id(100));
        assert_eq!(first.await.unwrap().0, Approval::No);
        assert!(w.open[0].3.is_cancelled() && w.s(0).queue.is_empty());
        assert!(matches!(w.open[0].2.try_recv(), Ok(Command::Close)));
        assert_ne!(w.front(), Id(100), "another one took the screen");
        assert!(!w.open[1].3.is_cancelled() && !second.is_finished());
        // Nothing can be asked on it any more.
        assert_eq!(w.ask(0, "touch three").await.unwrap().0, Approval::No);
        instances::leave(Id(100), Some("abc".into()), None);
        assert_eq!(instances::rows().len(), 2);
        // Told as a hint, since a line would split what it is streaming.
        let hint = w.s(1).hint.clone();
        assert!(hint.unwrap().contains("Closed nyq 100"));
        second.abort();
    }

    #[test]
    fn the_list_previews_searches_and_returns() {
        let mut w = Window::new(3);
        for (i, title) in ["parser", "docs", "release"].iter().enumerate() {
            w.s(i).footer.title = title.to_string();
            w.s(i).redraw();
        }
        w.s(2).turn_ended(State::Failed);
        assert_eq!(instances::rows()[2].state, State::Failed);
        let base = Instant::now();
        let mut ms = 0;
        let mut key = |w: &mut Window, code| {
            ms += 500;
            w.read(base + Duration::from_millis(ms), vec![press(code)]);
        };
        key(&mut w, KeyCode::Down);
        key(&mut w, KeyCode::Down);
        key(&mut w, KeyCode::Down);
        assert_eq!(w.front(), Id(102));
        assert_eq!(instances::rows()[2].state, State::Idle, "it was seen");
        // Escape goes back to where the list was opened.
        key(&mut w, KeyCode::Esc);
        assert_eq!(w.front(), Id(100));
        assert!(w.s(0).instances.is_none());
        // `/` searches; digits and `n` are text then.
        key(&mut w, KeyCode::Down);
        for c in "/docs".chars() {
            key(&mut w, KeyCode::Char(c));
        }
        assert_eq!(w.s(0).instances.as_ref().unwrap().visible().len(), 1);
        key(&mut w, KeyCode::Enter);
        assert_eq!(w.front(), Id(101));
        // Up on the first row closes the list.
        key(&mut w, KeyCode::Down);
        key(&mut w, KeyCode::Up);
        assert_eq!(w.front(), Id(100), "the row above");
        key(&mut w, KeyCode::Up);
        assert_eq!(w.front(), Id(101));
        assert!(w.s(1).instances.is_none());
    }

    #[test]
    fn a_typed_answer_takes_two_escapes_to_clear() {
        let mut s = screen();
        let (tx, mut rx) = oneshot::channel();
        s.question = Some(PendingQuestion {
            question: "q".into(),
            options: vec!["a".into()],
            selected: 0,
            menu: None,
            reply: tx,
        });
        let (cmd, _rx) = mpsc::unbounded_channel();
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        s.editor.set_text("my answer");
        s.on_key(esc, &cmd);
        assert_eq!(s.editor.text(), "my answer");
        s.on_key(esc, &cmd);
        assert!(s.editor.is_empty() && s.question.is_some());
        s.on_key(esc, &cmd);
        assert!(rx.try_recv().unwrap().is_none());
    }

    #[test]
    fn quitting_and_closing_ask_twice_while_a_turn_runs() {
        let w = Window::new(2);
        assert!(w.s(0).confirm_quit(), "nobody is busy");
        w.s(0).quit_armed = None;
        w.s(1).set_busy(Some("Working"), None);
        assert!(!w.s(0).confirm_quit());
        assert!(w.s(0).confirm_quit(), "the second try");
        // Its own turn does not count: /exit waits for that anyway.
        assert!(w.s(1).confirm_quit());

        assert!(w.s(1).instance_command("/close"));
        assert_eq!(w.s(1).request, None);
        assert!(w.s(1).instance_command("/close"));
        assert_eq!(w.s(1).request, Some(Request::Close(Id(101))));
    }

    #[test]
    fn instance_commands_run_at_once_during_a_turn() {
        let w = Window::new(1);
        let mut s = w.s(0);
        s.set_busy(Some("Working"), None);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        s.editor.set_text("/launch ");
        s.on_key(enter, &tx);
        assert_eq!(s.request.take(), Some(Request::Launch));
        s.editor.set_text("/launch work");
        s.on_key(enter, &tx);
        assert_eq!(s.request, None, "a profile is process-wide");
        assert!(s.queue.is_empty() && rx.try_recv().is_err());

        // Down opens the list from an empty input only.
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        s.editor.set_text("draft");
        s.on_key(down, &tx);
        assert!(s.instances.is_none());
        s.editor.set_text("");
        s.on_key(down, &tx);
        assert!(s.instances.is_some());
        // Delete never closes the only one.
        for _ in 0..2 {
            s.on_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), &tx);
        }
        assert_eq!(s.request, None);
        s.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(s.instances.is_none());
    }

    #[test]
    fn ctrl_x_still_cuts_a_selection() {
        let w = Window::new(1);
        let mut s = w.s(0);
        let (tx, _rx) = mpsc::unbounded_channel();
        s.editor.set_text("ab");
        s.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), &tx);
        s.on_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(s.editor.text(), "a");
        assert!(s.instances.is_none());
        s.on_key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(s.instances.is_some());
    }

    fn feed(s: &mut Screen, text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for l in text.lines() {
            s.md_line(l, &mut out);
        }
        s.flush_table(&mut out);
        out.iter()
            .map(|r| super::super::render::strip_ansi(r))
            .collect()
    }

    #[test]
    fn tables_are_buffered_and_laid_out() {
        let mut s = screen();
        let out = feed(&mut s, "Intro\n| a | bb |\n|---|---|\n| 1 | 2 |\n\nafter");
        assert_eq!(
            out,
            vec![
                "  Intro",
                "  a │ bb",
                "  ──┼───",
                "  1 │ 2",
                "  ",
                "  after"
            ]
        );
        // While streaming, rows wait until the table ends.
        let mut out = Vec::new();
        for l in ["| x | y |", "|---|---|", "| 1 | 2 |"] {
            s.md_line(l, &mut out);
        }
        assert!(out.is_empty() && s.table.len() == 3);
        s.md_line("done", &mut out);
        assert_eq!(out.len(), 4);
        assert!(s.table.is_empty());
        // A line with a pipe that isn't a table header comes out unchanged.
        assert_eq!(feed(&mut s, "a | b\nplain"), vec!["  a | b", "  plain"]);
        assert_eq!(feed(&mut s, "x | y"), vec!["  x | y"]);
        // Pipes inside code blocks are code.
        assert_eq!(feed(&mut s, "```\n| a |\n|---|\n```").len(), 4);
        assert!(s.table.is_empty());
    }

    fn meta(id: &str, cwd: &str, mins: i64) -> Meta {
        let when = chrono::Utc::now() - chrono::Duration::minutes(mins);
        Meta {
            id: id.into(),
            // Created long ago: ordering follows the last activity.
            created: when - chrono::Duration::days(mins),
            updated: when,
            cwd: cwd.into(),
            model: String::new(),
            title: format!("title {id}"),
            preview: format!("first prompt of {id}"),
            turns: 1,
            prefs: None,
            path: PathBuf::new(),
        }
    }

    #[test]
    fn session_picker_scopes_orders_and_filters() {
        let all = vec![
            meta("a", "/other", 1),
            meta("b", "/here", 5),
            meta("cur", "/here", 0),
            meta("c", "/here", 2),
        ];
        let mut m = SessionMenu::new(all.clone(), std::path::Path::new("/here"), Some("cur"));
        let ids = |m: &SessionMenu| m.visible().iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        assert!(!m.all);
        assert_eq!(ids(&m), ["c", "b"]);
        let key = |m: &mut Screen, code| {
            let (tx, _rx) = mpsc::unbounded_channel();
            m.on_sessions_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        };
        let mut s = Screen::new(Footer::default(), Editor::default(), PathBuf::new());
        s.sessions = Some(SessionMenu::new(
            all.clone(),
            std::path::Path::new("/here"),
            None,
        ));
        key(&mut s, KeyCode::Tab);
        let menu = s.sessions.as_ref().unwrap();
        assert!(menu.all);
        assert_eq!(ids(menu), ["cur", "a", "c", "b"]);
        m.all = true;
        m.filter = "other".into();
        assert_eq!(ids(&m), ["a"]);
        m.filter = "TITLE B".into();
        assert_eq!(ids(&m), ["b"]);
        m.filter = "prompt of c".into();
        assert_eq!(ids(&m), ["c"]);
        // Nothing here: start on every workspace.
        assert!(SessionMenu::new(all, std::path::Path::new("/nowhere"), None).all);
    }

    #[test]
    fn relative_times() {
        let now = chrono::Utc::now();
        let ago_s = |s: i64| ago(now - chrono::Duration::seconds(s), now);
        assert_eq!(ago_s(5), "just now");
        assert_eq!(ago_s(-5), "just now");
        assert_eq!(ago_s(120), "2m ago");
        assert_eq!(ago_s(3 * 3600), "3h ago");
        assert_eq!(ago_s(2 * 86_400), "2d ago");
        assert_eq!(ago_s(15 * 86_400), "2w ago");
        assert_eq!(ago_s(400 * 86_400).len(), 10);
    }

    #[test]
    fn steering_keeps_slash_commands_queued() {
        let mut queue = vec![
            (Queued::Steer, "look at main".into()),
            (Queued::Steer, "/compact now".into()),
            (Queued::Steer, "after slash".into()),
            (Queued::FollowUp, "later".into()),
            (Queued::Steer, "/model gpt".into()),
            (Queued::Steer, "  /model x".into()),
        ];
        assert_eq!(
            take_steer_texts(&mut queue),
            vec!["look at main".to_string()]
        );
        assert_eq!(
            queue,
            vec![
                (Queued::Steer, "/compact now".into()),
                (Queued::Steer, "after slash".into()),
                (Queued::FollowUp, "later".into()),
                (Queued::Steer, "/model gpt".into()),
                (Queued::Steer, "  /model x".into()),
            ]
        );
    }

    #[tokio::test]
    async fn a_queued_message_wakes_the_turn_unless_a_command_comes_first() {
        let mut s = screen();
        s.editor.set_skills(vec![("pdf".into(), String::new())]);
        s.set_busy(Some("Working"), Some(CancellationToken::new()));
        let shared = Arc::new(Mutex::new(s));
        let (tx, _rx) = mpsc::unbounded_channel();
        let send = |text: &str| {
            let mut s = lock(&shared);
            s.editor.set_text(text);
            s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        };
        let waiting = || {
            let steering = TuiSteering(shared.clone());
            tokio::spawn(async move { steering.waiting().await })
        };
        let first = waiting();
        tokio::task::yield_now().await;
        assert!(!first.is_finished());
        send("use tabs");
        first.await.unwrap();
        assert!(!next_turn_waits(&lock(&shared).queue));

        lock(&shared).queue = vec![
            (Queued::FollowUp, "later".into()),
            (Queued::Steer, "/compact".into()),
            (Queued::Steer, "after".into()),
        ];
        assert!(!steers(&lock(&shared).queue));
        send("use the pdf skill on it");
        let s = lock(&shared);
        assert_eq!(s.queue.last().unwrap().0, Queued::NextTurn);
        assert!(steers(&s.queue) && next_turn_waits(&s.queue));
    }

    #[test]
    fn model_and_effort_menus_open_during_a_turn() {
        let mut s = screen();
        let (tx, mut rx) = mpsc::unbounded_channel();
        s.footer.efforts = vec!["low".into(), "high".into()];
        s.set_busy(Some("Working"), Some(CancellationToken::new()));
        s.on_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &tx,
        );
        assert!(std::mem::take(&mut s.models_request) && rx.try_recv().is_err());
        for effort in [Some("low"), Some("high"), None] {
            s.on_key(
                KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                &tx,
            );
            assert_eq!(s.footer.effort.as_deref(), effort);
            assert!(matches!(rx.try_recv(), Ok(Command::CycleEffort)));
        }
        s.editor.set_text("/effort");
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(s.efforts.is_some() && s.queue.is_empty());
    }

    #[test]
    fn follow_up_stops_at_a_slash_command() {
        let mut queue = vec![
            (Queued::FollowUp, "/new".into()),
            (Queued::FollowUp, "next prompt".into()),
        ];
        assert!(take_follow_up_text(&mut queue).is_none());
        assert_eq!(queue.len(), 2);
        queue.remove(0);
        assert_eq!(
            take_follow_up_text(&mut queue).as_deref(),
            Some("next prompt")
        );
        let mut joined = vec![
            (Queued::FollowUp, "one".into()),
            (Queued::FollowUp, "two".into()),
        ];
        assert_eq!(take_follow_up_text(&mut joined).as_deref(), Some("one"));
        assert_eq!(joined.len(), 1);
    }

    #[test]
    fn question_newlines_are_rows_and_controls_are_stripped() {
        let mut s = screen();
        s.width = 20;
        s.height = 24;
        let (tx, _rx) = oneshot::channel();
        s.question = Some(PendingQuestion {
            question: "line\n\x1b]52;c;eA==\x07next".into(),
            options: vec!["ok\nmore".into()],
            selected: 0,
            menu: None,
            reply: tx,
        });
        let (rows, _, _) = s.pane();
        let text = rows.join("\n");
        assert!(text.contains("line"), "{text}");
        assert!(text.contains("next"), "{text}");
        assert!(!text.contains("\x1b]52"), "{text}");
        assert!(rows.iter().all(|r| visible_width(r) <= 20), "{rows:?}");
    }

    #[test]
    fn pane_rows_stay_within_width() {
        let mut s = screen();
        s.width = 30;
        s.height = 40;
        s.busy = Some((
            "Running an extremely long tool name that must not wrap".into(),
            Instant::now(),
        ));
        let (tx, _rx) = oneshot::channel();
        s.approval = Some(PendingApproval {
            title: "Approve".into(),
            lines: vec!["x".repeat(400)],
            prewrapped: false,
            scroll: 0,
            rule: None,
            save_rule: None,
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review: None,
            reply: tx,
        });
        let (rows, _, _) = s.pane();
        assert!(rows.iter().all(|r| visible_width(r) <= 30), "{rows:?}");
        s.approval = None;
        s.menu = Some(ModelMenu {
            choices: Vec::new(),
            tabs: vec!["All".into()],
            tab: 0,
            filter: "y".repeat(200),
            selected: 0,
            loading: false,
            warnings: Vec::new(),
            steps: None,
        });
        let (rows, _, _) = s.pane();
        assert!(rows.iter().all(|r| visible_width(r) <= 30), "{rows:?}");
    }

    #[test]
    fn tool_rows_keep_the_path_visible() {
        let mut s = screen();
        s.width = 24;
        s.height = 40;
        let row = |target: &str, note: &str| ToolRow {
            tool: "read_file".into(),
            verb: "Read".into(),
            target: target.into(),
            note: note.into(),
            detail: Vec::new(),
            status: Status::Ok,
            diff: None,
            started: Instant::now(),
            took: Some(Duration::from_secs(2)),
        };
        s.tools = vec![row("a.rs", ""), row("src/lib.rs", "+1")];
        let (rows, _, _) = s.pane();
        assert!(
            rows.iter()
                .any(|r| super::super::render::strip_ansi(r).contains("src/lib.rs")),
            "{rows:?}"
        );
        assert!(rows.iter().all(|r| visible_width(r) <= 24), "{rows:?}");
    }

    #[test]
    fn approval_esc_cancels_and_ctrl_d_exits() {
        let mut s = screen();
        let cancel = CancellationToken::new();
        s.cancel = Some(cancel.clone());
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(PendingApproval {
            title: "t".into(),
            lines: Vec::new(),
            prewrapped: false,
            scroll: 0,
            rule: None,
            save_rule: None,
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review: None,
            reply: tx,
        });
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        s.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &cmd_tx);
        assert_eq!(rx.try_recv().unwrap(), (Approval::No, None));
        assert!(cancel.is_cancelled());
        assert!(s.approval.is_none());

        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(PendingApproval {
            title: "t".into(),
            lines: Vec::new(),
            prewrapped: false,
            scroll: 0,
            rule: None,
            save_rule: None,
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review: None,
            reply: tx,
        });
        s.on_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert_eq!(rx.try_recv().unwrap(), (Approval::No, None));
        assert!(matches!(cmd_rx.try_recv().unwrap(), Command::Exit));
    }

    #[test]
    fn ctrl_c_answers_no_and_keeps_the_turn() {
        let mut s = screen();
        let cancel = CancellationToken::new();
        s.cancel = Some(cancel.clone());
        let (tx, _rx) = mpsc::unbounded_channel();
        let (answer, mut reply) = oneshot::channel();
        let mut a = pending_approval(answer, None);
        a.note = "not sent".into();
        s.approval = Some(a);
        s.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE), &tx);
        assert_eq!(s.approval.as_ref().unwrap().selected, Some(0));
        s.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), &tx);
        assert!(s.approval.as_ref().unwrap().selected > Some(0), "wraps");
        s.on_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &tx,
        );
        assert_eq!(reply.try_recv().unwrap(), (Approval::No, None));
        assert!(s.approval.is_none() && !cancel.is_cancelled());
    }

    #[test]
    fn list_keys_queue_and_sessions_shortcut() {
        let mut s = screen();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);
        s.sessions = Some(SessionMenu::new(
            vec![meta("a", "/here", 1), meta("b", "/here", 2)],
            std::path::Path::new("/here"),
            None,
        ));
        s.on_key(ctrl('j'), &tx);
        assert_eq!(s.sessions.as_ref().unwrap().selected, 1);
        s.on_key(ctrl('k'), &tx);
        assert_eq!(s.sessions.as_ref().unwrap().selected, 0);
        s.on_key(plain(KeyCode::Esc), &tx);

        // Up on an empty input takes a waiting message back; with none it
        // is the history again.
        s.editor.push_history("before");
        s.queue = vec![(Queued::Steer, "waiting".into())];
        s.on_key(plain(KeyCode::Up), &tx);
        assert_eq!((s.editor.text().as_str(), s.queue.len()), ("waiting", 0));
        let sessions = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::SUPER);
        s.on_key(sessions, &tx);
        assert!(rx.try_recv().is_err(), "a draft is not left behind");
        s.editor.set_text("");
        s.on_key(plain(KeyCode::Up), &tx);
        assert_eq!(s.editor.text(), "before");
        s.editor.set_text("");
        s.on_key(sessions, &tx);
        assert!(matches!(rx.try_recv(), Ok(Command::Submit(t)) if t == "/resume all"));
    }

    #[test]
    fn approval_shortcuts_require_plain_or_shift_keys() {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        for ch in "yYaAsSlLnNvV1".chars() {
            for modifiers in [
                KeyModifiers::NONE,
                KeyModifiers::SHIFT,
                KeyModifiers::CONTROL,
                KeyModifiers::ALT,
                KeyModifiers::SUPER,
                KeyModifiers::HYPER,
                KeyModifiers::META,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                KeyModifiers::ALT | KeyModifiers::SHIFT,
            ] {
                let mut s = screen();
                let (tx, mut rx) = oneshot::channel();
                s.approval = Some(PendingApproval {
                    title: "Approve".into(),
                    lines: Vec::new(),
                    prewrapped: false,
                    scroll: 0,
                    rule: Some("bash:git status".into()),
                    save_rule: Some("bash:git status".into()),
                    trust_session: false,
                    origin: None,
                    note: String::new(),
                    noting: false,
                    selected: None,
                    review: Some("preview".into()),
                    reply: tx,
                });
                s.on_key(KeyEvent::new(KeyCode::Char(ch), modifiers), &cmd_tx);
                let plain = modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT;
                if plain && matches!(ch, 'v' | 'V') {
                    assert!(s.viewer.is_some());
                    assert!(s.approval.is_some());
                } else if plain {
                    let expected = match ch.to_ascii_lowercase() {
                        'y' | '1' => Approval::Yes,
                        'a' => Approval::Always,
                        's' => Approval::AlwaysSave,
                        'l' => Approval::AlwaysSaveLocal,
                        'n' => Approval::No,
                        _ => unreachable!(),
                    };
                    assert_eq!(rx.try_recv().unwrap(), (expected, None));
                } else {
                    assert!(rx.try_recv().is_err(), "{ch} {modifiers:?}");
                    assert!(s.approval.is_some());
                    assert!(s.viewer.is_none());
                }
            }
        }
    }

    #[test]
    fn rebound_keys_never_answer_an_approval() {
        let (keys, warnings) = super::super::keys::Keymap::parse(
            "reload = \"ctrl+y\"\nexpand_tools = \"alt+y\"\nsubmit = [\"enter\", \"ctrl+a\"]\nclear = \"ctrl+n\"",
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let pending = |tx| PendingApproval {
            title: "Approve".into(),
            lines: Vec::new(),
            prewrapped: false,
            scroll: 0,
            rule: Some("bash:ls".into()),
            save_rule: Some("bash:ls".into()),
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review: Some("preview".into()),
            reply: tx,
        };
        for (code, modifiers) in [
            (KeyCode::Char('y'), KeyModifiers::CONTROL),
            (KeyCode::Char('y'), KeyModifiers::ALT),
            (KeyCode::Char('a'), KeyModifiers::CONTROL),
            (KeyCode::Char('n'), KeyModifiers::CONTROL),
            (KeyCode::Enter, KeyModifiers::NONE),
        ] {
            let mut s = screen();
            s.set_keys(keys.clone());
            let (tx, mut rx) = oneshot::channel();
            s.approval = Some(pending(tx));
            s.on_key(KeyEvent::new(code, modifiers), &cmd_tx);
            assert!(rx.try_recv().is_err(), "{code:?} {modifiers:?}");
            assert!(s.approval.is_some());
            // The rebound review key opens the review instead.
            assert_eq!(s.viewer.is_some(), modifiers == KeyModifiers::ALT);
        }
    }

    #[test]
    fn thinking_picker_selects_and_preserves_the_draft() {
        let mut s = screen();
        s.footer.efforts = vec!["low".into(), "high".into()];
        s.footer.effort = Some("high".into());
        s.editor.set_text("unfinished prompt");
        s.open_efforts();
        assert_eq!(s.efforts.as_ref().unwrap().selected, 2);
        assert!(s.upgrade_facts().menu);
        let (tx, mut rx) = mpsc::unbounded_channel();
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(s.efforts.is_none());
        assert_eq!(s.editor.text(), "unfinished prompt");
        assert!(
            matches!(rx.try_recv().unwrap(), Command::Submit(value) if value == "/effort high")
        );
        s.open_efforts();
        s.open_permission_modes();
        assert!(s.efforts.is_none());
        s.open_efforts();
        assert!(s.modes.is_none());
        s.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &tx);
        assert!(s.efforts.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn thinking_picker_queues_changes_while_busy() {
        let mut s = screen();
        s.set_busy(Some("Working"), Some(CancellationToken::new()));
        s.open_efforts();
        let (tx, mut rx) = mpsc::unbounded_channel();
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(s.queue.len(), 1);
        assert_eq!(s.queue[0].1, "/effort auto");
    }

    #[test]
    fn setup_input_keeps_text_out_of_the_editor() {
        let mut s = screen();
        s.editor.set_text("unfinished prompt");
        let (tx, mut rx) = oneshot::channel();
        s.secret = Some(PendingSecret {
            masked: false,
            prompt: "Endpoint".into(),
            text: String::new(),
            reply: tx,
        });
        let (commands, mut command_rx) = mpsc::unbounded_channel();
        for ch in "https://local.test/v1".chars() {
            s.on_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &commands,
            );
        }
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &commands);
        assert_eq!(rx.try_recv().unwrap(), Some("https://local.test/v1".into()));
        assert_eq!(s.editor.text(), "unfinished prompt");
        assert!(s.secret.is_none());
        assert!(command_rx.try_recv().is_err());
    }

    #[test]
    fn rebound_global_keys() {
        let (keys, _) = super::super::keys::Keymap::parse("expand_tools = \"f5\"\nmodel_menu = []");
        let mut s = screen();
        s.set_keys(keys);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        s.on_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert!(s.viewer.is_none());
        s.on_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert!(cmd_rx.try_recv().is_err(), "model_menu is unbound");
        s.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE), &cmd_tx);
        assert!(s.viewer.is_some());
        s.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE), &cmd_tx);
        assert!(s.viewer.is_none(), "the same key closes it");
        s.on_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &cmd_tx,
        );
        assert!(matches!(
            cmd_rx.try_recv().unwrap(),
            Command::CyclePermissionMode
        ));
        s.set_busy(Some("Working"), None);
        s.on_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &cmd_tx,
        );
        assert!(cmd_rx.try_recv().is_err(), "not while a turn runs");
        assert!(s.hint.is_some());
    }

    #[test]
    fn a_turn_takes_two_escapes_to_interrupt() {
        let mut s = screen();
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        s.set_busy(Some("Working"), Some(cancel.clone()));
        let press = |s: &mut Screen, code| s.on_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        press(&mut s, KeyCode::Esc);
        assert!(!cancel.is_cancelled());
        assert_eq!(s.hint.as_deref(), Some("esc again to interrupt"));
        // Another key in between starts over.
        press(&mut s, KeyCode::Char('x'));
        press(&mut s, KeyCode::Esc);
        assert!(!cancel.is_cancelled());
        press(&mut s, KeyCode::Esc);
        assert!(cancel.is_cancelled());
        // A trace can say which key it was and how far apart the presses were.
        let stops = crate::diagnostics::noted("key_stop");
        assert!(stops
            .iter()
            .any(|k| k["key"] == "esc" && k["gap_ms"].is_u64()));
    }

    #[test]
    fn classic_groups_and_status_line_read_like_sentences() {
        chrome::test_style(false);
        let mut s = screen();
        s.width = 100;
        s.height = 40;
        s.footer.model = "m".into();
        s.footer.permission_mode = "yolo".into();
        s.footer.fast = true;
        s.set_busy(Some("Working"), None);
        for (tool, target) in [("read_file", "a.rs"), ("read_file", "b.rs"), ("grep", "x")] {
            s.tool_start(tool, target);
            s.tool_end(&ToolOutput::ok("ok"));
        }
        s.tool_start("bash", "cargo test");
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("● Read 2 files, searched files, running a command"),
            "{text}"
        );
        assert!(text.contains("└ Running cargo test"), "{text}");
        s.tool_end(&ToolOutput::ok("ok"));
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("searched files, ran a command"), "{text}");
        let footer = super::super::render::strip_ansi(&s.footer_line());
        assert!(footer.starts_with("full-access · m · ⚡"), "{footer}");
        assert!(!footer.contains("yolo"), "{footer}");
    }

    #[test]
    fn save_key_only_when_offered() {
        let mut s = screen();
        s.width = 80;
        s.height = 40;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let pending = |save: Option<&str>, tx| PendingApproval {
            title: "Called wiki.ask".into(),
            lines: Vec::new(),
            prewrapped: false,
            scroll: 0,
            rule: Some("`mcp__wiki__ask`".into()),
            save_rule: save.map(str::to_string),
            trust_session: false,
            origin: Some("subagent · Count files".into()),
            note: String::new(),
            noting: false,
            selected: None,
            review: None,
            reply: tx,
        };
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending(None, tx));
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("subagent · Count files") && !text.contains("save"),
            "{text}"
        );
        s.on_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &cmd_tx,
        );
        assert!(rx.try_recv().is_err() && s.approval.is_some());
        s.approval = None;

        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending(Some("mcp__wiki__ask"), tx));
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("Save this exact action, same arguments only"),
            "{text}"
        );
        s.on_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            &cmd_tx,
        );
        assert_eq!(rx.try_recv().unwrap(), (Approval::AlwaysSave, None));
        assert!(s.approval.is_none());

        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending(Some("mcp__wiki__ask"), tx));
        s.on_key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
            &cmd_tx,
        );
        assert_eq!(rx.try_recv().unwrap(), (Approval::AlwaysSaveLocal, None));
    }

    #[test]
    fn help_menu_runs_and_slash_arguments_complete() {
        let mut s = screen();
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        s.editor = Editor::new(
            vec![],
            vec![
                ("/help".into(), "show commands".into()),
                ("/permissions".into(), "perms".into()),
            ],
        );
        s.open_help();
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("Help 2") && text.contains("[All]") && text.contains("Security"),
            "{text}"
        );
        for ch in "perm".chars() {
            s.on_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &cmd_tx,
            );
        }
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &cmd_tx);
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Submit(c)) if c == "/permissions"));
        assert!(s.help.is_none());

        // Right after the space, Enter runs what was typed; after picking, the pick.
        s.editor.set_text("/permissions ");
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &cmd_tx);
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Submit(c)) if c == "/permissions "));
        s.editor.set_text("/permissions ");
        s.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &cmd_tx);
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &cmd_tx);
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Submit(c)) if c == "/permissions auto"));
        s.editor.set_text("/permissions rem");
        s.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &cmd_tx);
        assert_eq!(
            s.editor.text(),
            "/permissions remember ",
            "options that need more input are inserted"
        );
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn skills_menu_inserts_and_removes() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join(".claude/skills/pdf");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: pdf\ndescription: Fill PDF forms\n---\nbody\n",
        )
        .unwrap();
        let skills = crate::skills::discover_with(&t.path().join("home"), None, t.path());
        let entry = |managed| super::super::skills_menu::Entry {
            group: crate::skills::source(&skills[0]),
            managed,
            disabled: false,
            files: 0,
            info: Vec::new(),
            skill: skills[0].clone(),
        };
        let mut s = screen();
        s.width = 80;
        s.height = 40;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let key = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let targets = super::super::skills_menu::Targets::default;
        s.open_skills(vec![entry(false)], targets());
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("Skills 1") && text.contains("[All 1]  Claude Code 1"),
            "{text}"
        );
        assert!(
            text.contains("pdf")
                && text.contains("Fill PDF forms")
                && text.contains("Claude Code · project"),
            "{text}"
        );
        s.on_key(key(KeyCode::Delete), &cmd_tx);
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("only removes skills it installed"), "{text}");
        s.on_key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert!(s.skills.is_none());
        assert_eq!(s.editor.text(), "/pdf ");

        // Enter sends the skill on its own.
        s.editor.set_text("");
        s.open_skills(vec![entry(false)], targets());
        s.on_key(key(KeyCode::Enter), &cmd_tx);
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Submit(c)) if c == "/pdf"));
        assert!(s.skills.is_none());

        s.open_skills(vec![entry(true)], targets());
        s.on_key(key(KeyCode::Delete), &cmd_tx);
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("Remove skill pdf"), "{text}");
        s.on_key(key(KeyCode::Char('y')), &cmd_tx);
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Submit(c)) if c == "/skills remove pdf"));
        // The menu stays open for the result.
        assert!(s.menu_notice("Removed skill 'pdf'.", false));
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("Removed skill 'pdf'."), "{text}");
        s.refresh_skills(Vec::new());
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("No skills yet"), "{text}");
        s.on_key(key(KeyCode::Esc), &cmd_tx);
        assert!(!s.menu_notice("x", false), "no menu open");
    }

    #[test]
    fn tools_menu_shows_details_and_runs_toggles() {
        let mut s = screen();
        s.width = 80;
        s.height = 40;
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let key = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let spec = crate::types::ToolSpec {
            name: "bash".into(),
            description: "Run a shell command".into(),
            parameters: serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
        };
        let perms = crate::permissions::Permissions::default();
        let entries = super::super::tools_menu::entries(
            vec![(spec, false, true)],
            &Default::default(),
            &perms,
            &Default::default(),
            std::path::Path::new("/w"),
            crate::permissions::Mode::Ask,
        );
        s.open_tools(entries);
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("Tools 1")
                && text.contains("[All 1]  Built-in 1")
                && text.contains("asks"),
            "{text}"
        );
        s.on_key(
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert!(matches!(cmd_rx.try_recv(), Ok(Command::Submit(c)) if c == "/tools disable bash"));
        assert!(s.tools_open());
        s.on_key(key(KeyCode::Esc), &cmd_tx);
        assert!(!s.tools_open());
    }

    #[test]
    fn tab_attaches_a_note_to_the_answer() {
        let mut s = screen();
        s.width = 80;
        s.height = 40;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let key = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(PendingApproval {
            title: "Run cargo test".into(),
            lines: Vec::new(),
            prewrapped: false,
            scroll: 0,
            rule: None,
            save_rule: None,
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review: None,
            reply: tx,
        });
        s.on_key(key(KeyCode::Tab), &cmd_tx);
        // While typing a note, y/n are text, not answers.
        for ch in "use nextest".chars() {
            s.on_key(key(KeyCode::Char(ch)), &cmd_tx);
        }
        assert!(rx.try_recv().is_err());
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("note use nextest"), "{text}");
        s.on_key(key(KeyCode::Enter), &cmd_tx);
        s.on_key(key(KeyCode::Char('n')), &cmd_tx);
        assert_eq!(
            rx.try_recv().unwrap(),
            (Approval::No, Some("use nextest".to_string()))
        );

        // Esc while typing clears the note instead of interrupting.
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(PendingApproval {
            title: "t".into(),
            lines: Vec::new(),
            prewrapped: false,
            scroll: 0,
            rule: None,
            save_rule: None,
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review: None,
            reply: tx,
        });
        s.on_key(key(KeyCode::Tab), &cmd_tx);
        s.on_key(key(KeyCode::Char('x')), &cmd_tx);
        s.on_key(key(KeyCode::Esc), &cmd_tx);
        s.on_key(key(KeyCode::Char('y')), &cmd_tx);
        assert_eq!(rx.try_recv().unwrap(), (Approval::Yes, None));
    }

    fn pending_approval(
        tx: oneshot::Sender<(Approval, Option<String>)>,
        review: Option<String>,
    ) -> PendingApproval {
        PendingApproval {
            title: "Edited a.rs".into(),
            lines: (0..30).map(|i| format!("line {i}")).collect(),
            prewrapped: false,
            scroll: 0,
            rule: Some("edits".into()),
            save_rule: None,
            trust_session: false,
            origin: None,
            note: String::new(),
            noting: false,
            selected: None,
            review,
            reply: tx,
        }
    }

    #[test]
    fn approval_choices_take_arrows_numbers_and_review() {
        let mut s = screen();
        s.width = 100;
        s.height = 50;
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, Some("@@ -1 +1 @@\n-a\n+b".into())));
        s.on_key(key(KeyCode::Enter), &cmd_tx);
        assert!(rx.try_recv().is_err(), "Enter alone never approves");
        s.on_key(key(KeyCode::Down), &cmd_tx);
        s.on_key(key(KeyCode::Down), &cmd_tx);
        assert_eq!(s.approval.as_ref().unwrap().selected, Some(1));
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            text.contains("› a  2. Always allow edits") && text.contains("v Review"),
            "{text}"
        );
        s.on_key(key(KeyCode::PageDown), &cmd_tx);
        assert_eq!(s.approval.as_ref().unwrap().scroll, MAX_PREVIEW - 1);
        // The review covers the prompt; its keys go to the viewer until it closes.
        s.on_key(key(KeyCode::Char('v')), &cmd_tx);
        assert!(s.viewer.is_some() && s.review.is_some());
        s.on_key(key(KeyCode::Char('y')), &cmd_tx);
        assert!(rx.try_recv().is_err());
        s.on_key(key(KeyCode::Char('q')), &cmd_tx);
        assert!(s.viewer.is_none() && s.review.is_none() && s.approval.is_some());
        s.on_key(key(KeyCode::Enter), &cmd_tx);
        assert_eq!(rx.try_recv().unwrap(), (Approval::Always, None));

        let (tx, mut rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        s.on_key(key(KeyCode::Char('v')), &cmd_tx);
        assert!(s.viewer.is_none());
        s.on_key(key(KeyCode::Char('3')), &cmd_tx);
        assert_eq!(rx.try_recv().unwrap(), (Approval::No, None));
    }

    #[test]
    fn ctrl_g_aborts_history_search_instead_of_upgrading() {
        let mut s = screen();
        s.editor = Editor::new(vec!["cargo build".into()], Vec::new());
        s.editor.set_text("draft");
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        s.on_key(ctrl('r'), &cmd_tx);
        assert!(s.editor.searching());
        for c in "cargo".chars() {
            s.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), &cmd_tx);
        }
        assert_eq!(s.editor.text(), "cargo build");
        s.on_key(ctrl('g'), &cmd_tx);
        assert!(!s.editor.searching());
        assert_eq!(s.editor.text(), "draft");
        assert!(cmd_rx.try_recv().is_err());
        assert_ne!(
            s.hint.as_deref(),
            Some("submit or clear the current prompt before upgrading")
        );
    }

    #[test]
    fn edits_show_a_folded_numbered_diff_and_groups_can_collapse() {
        let mut s = screen();
        s.width = 50;
        s.height = 60;
        s.tool_start("edit_file", "a.rs");
        let d: String = "--- a/a.rs\n+++ b/a.rs\n@@ -1,20 +1,20 @@\n".to_string()
            + &(0..20)
                .map(|i| format!("-old {i}\n+new {i}\n"))
                .collect::<String>();
        s.tool_end(&ToolOutput {
            content: "Edited a.rs.".into(),
            display: Some(d),
            ..ToolOutput::default()
        });
        let mut rows = Vec::new();
        s.tool_rows(&mut rows, false);
        let plain: Vec<String> = rows
            .iter()
            .map(|r| super::super::render::strip_ansi(r))
            .collect();
        assert!(plain[0].starts_with("✓ Edited a.rs +20 -20"), "{plain:?}");
        assert_eq!(plain[1], "  │  1 - old 0");
        assert_eq!(
            plain.last().unwrap(),
            "  │ … 28 more lines (ctrl+o to view)"
        );
        assert_eq!(plain.len(), 2 + INLINE_DIFF_ROWS);
        s.tool_start("read_file", "b.rs");
        crate::settings::install(crate::settings::Settings {
            collapse_tool_calls: true,
            ..Default::default()
        });
        let mut rows = Vec::new();
        s.tool_rows(&mut rows, false);
        crate::settings::install(crate::settings::Settings::default());
        assert_eq!(rows.len(), 1, "{rows:?}");
    }

    #[test]
    fn working_line_tallies_and_pauses_for_prompts() {
        let mut s = screen();
        s.width = 120;
        s.height = 40;
        s.set_busy(Some("Working"), None);
        s.tool_start("read_file", "a");
        s.tool_start("grep", "x");
        s.tool_start("bash", "ls");
        s.turn_tokens = (1500, 20);
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        let line = text
            .lines()
            .find(|l| l.starts_with("⠋ Running bash"))
            .unwrap_or_default();
        assert!(
            line.starts_with("⠋ Running bash · 0s · ↑1.5k ↓20 · 2 read, 1 command "),
            "{text}"
        );
        assert!(
            line.ends_with(" esc twice to interrupt") && visible_width(line) == 120,
            "{text}"
        );
        assert!(
            text.contains("├ ⠋ Read a") && text.contains("│ › Steer the current task"),
            "{text}"
        );
        let (tx, _rx) = oneshot::channel();
        s.approval = Some(pending_approval(tx, None));
        s.redraw();
        assert!(s.pause_start.is_some());
        s.busy.as_mut().unwrap().1 -= Duration::from_secs(5);
        s.pause_start = Some(Instant::now() - Duration::from_secs(4));
        assert_eq!(s.working_time(s.busy.as_ref().unwrap().1).as_secs(), 1);
        s.approval = None;
        s.redraw();
        assert!(s.pause_start.is_none() && s.paused >= Duration::from_secs(4));

        // A compaction shows its own progress and time; the turn's stand still.
        s.set_compacting(Some(0));
        s.compacting.as_mut().unwrap().1 -= Duration::from_secs(75);
        s.set_compacting(Some(66));
        assert!(s.pause_start.is_some());
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("⠋ Compacting 66% · 1m15s "), "{text}");
        chrome::test_style(false);
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("• Compacting 66% (1m15s · "), "{text}");
        chrome::test_style(true);
        s.set_compacting(None);
        assert!(s.pause_start.is_none());
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("⠋ Running bash"), "{text}");
        assert_eq!(tally_text(&[("edit", 2), ("tool", 1)]), "2 edited, 1 tool");
    }

    #[test]
    fn classic_style_keeps_the_plain_look() {
        chrome::test_style(false);
        let mut s = screen();
        s.width = 80;
        s.height = 40;
        s.footer.model = "m".into();
        s.set_busy(Some("Working"), None);
        s.tool_start("edit_file", "a.rs");
        let diff = "@@ -1 +1 @@\n-old\n+new\n";
        s.tool_end(&ToolOutput {
            content: "Edited a.rs.".into(),
            display: Some(diff.into()),
            ..ToolOutput::default()
        });
        let text = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(text.contains("● Edited a.rs +1 / -1"), "{text}");
        assert!(
            text.contains("• Working (0s · 1 edited · esc twice to interrupt)"),
            "{text}"
        );
        assert!(text.lines().any(|l| l == "┃ "), "{text}");
        assert!(!text.contains('╭') && !text.contains('✓'), "{text}");
        let banner = super::super::render::strip_ansi(
            &chrome::banner("0.4", &s.footer, &s.keys, 80, 0).join("\n"),
        );
        assert!(banner == "𝒏yq v0.4 · Run /help for commands", "{banner}");
    }

    #[test]
    fn plain_terminals_get_no_colors_or_unicode() {
        // NO_COLOR, and a locale that isn't UTF-8.
        super::super::theme::test_mode(true, true, true);
        let mut s = screen();
        s.width = 60;
        s.height = 40;
        s.footer.model = "m".into();
        s.footer.permission_mode = "yolo".into();
        s.footer.branch = Some("main".into());
        s.set_busy(Some("Working"), None);
        s.tool_start("edit_file", "a.rs");
        let diff = "@@ -1 +1 @@\n-old\n+new\n";
        s.tool_end(&ToolOutput {
            content: "Edited a.rs.".into(),
            display: Some(diff.into()),
            ..ToolOutput::default()
        });
        s.tool_start("bash", "ls");
        s.turn_tokens = (10, 2);
        let mut rows = s.pane().0;
        s.tool_rows(&mut rows, false);
        for r in &rows {
            let params = r
                .split("\x1b[")
                .skip(1)
                .flat_map(|e| e.split('m').next().unwrap_or("").split(';'));
            assert!(
                params
                    .clone()
                    .all(|p| !matches!(p.parse::<u8>(), Ok(30..=49 | 90..=107))),
                "{r:?}"
            );
            let folded = super::super::render::strip_ansi(&chrome::fold(r));
            assert!(folded.is_ascii(), "{folded:?}");
        }
        let text = super::super::render::strip_ansi(&chrome::fold(&rows.join("\n")));
        assert!(
            text.contains("| + Edited a.rs +1 -1") && text.contains("| | 1 - old"),
            "{text}"
        );
        assert!(
            text.contains("| > Steer the current task") && text.contains("yolo - git:main"),
            "{text}"
        );
    }

    #[test]
    fn window_title_follows_session_and_work() {
        let mut s = screen();
        s.footer.cwd = "/work/proj".into();
        assert_eq!(s.window_title(), "proj · nyq");
        s.footer.title = "Fix login\x07 bug".into();
        s.busy = Some(("Working".into(), Instant::now()));
        assert_eq!(s.window_title(), "• Fix login bug · nyq");
        s.footer.cwd.clear();
        s.footer.title.clear();
        assert_eq!(s.window_title(), "• nyq");
    }

    #[test]
    fn dropping_ask_clears_the_question() {
        let screen = Arc::new(Mutex::new(screen()));
        let mut ui = TuiUi {
            screen: Arc::clone(&screen),
            cwd: PathBuf::new(),
            note: None,
        };
        let options = vec!["a".to_string()];
        let mut fut = Box::pin(Ui::ask(&mut ui, "pick", &options));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert!(lock(&screen).question.is_some());
        drop(fut);
        assert!(lock(&screen).question.is_none());
    }

    #[test]
    fn interrupting_shows_stopping_until_the_turn_ends() {
        let mut s = screen();
        let cancel = CancellationToken::new();
        s.set_busy(Some("Working"), Some(cancel.clone()));
        s.set_label("Running bash");
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        for _ in 0..2 {
            s.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &cmd_tx);
        }
        assert!(cancel.is_cancelled());
        assert_eq!(s.busy.as_ref().unwrap().0, STOPPING);
        // Progress from work that is still winding down keeps the label.
        s.set_label("Running edit file");
        assert_eq!(s.busy.as_ref().unwrap().0, STOPPING);
        // The turn ended: the next one starts fresh.
        s.set_busy(None, None);
        s.set_busy(Some("Working"), Some(CancellationToken::new()));
        s.set_label("Thinking");
        assert_eq!(s.busy.as_ref().unwrap().0, "Thinking");
    }

    #[test]
    fn question_interrupt_cancels_and_ctrl_d_exits() {
        let mut s = screen();
        let cancel = CancellationToken::new();
        s.cancel = Some(cancel.clone());
        let (tx, mut rx) = oneshot::channel();
        s.question = Some(PendingQuestion {
            question: "q".into(),
            options: vec!["a".into()],
            selected: 0,
            menu: None,
            reply: tx,
        });
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        s.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &cmd_tx);
        assert!(rx.try_recv().unwrap().is_none());
        assert!(cancel.is_cancelled());
        assert!(s.question.is_none());
        assert!(cmd_rx.try_recv().is_err());

        let cancel = CancellationToken::new();
        s.cancel = Some(cancel.clone());
        let (tx, mut rx) = oneshot::channel();
        s.question = Some(PendingQuestion {
            question: "q".into(),
            options: vec!["a".into()],
            selected: 0,
            menu: None,
            reply: tx,
        });
        s.on_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert!(rx.try_recv().unwrap().is_none());
        assert!(cancel.is_cancelled());
        assert!(cmd_rx.try_recv().is_err());

        let (tx, _rx) = oneshot::channel();
        s.question = Some(PendingQuestion {
            question: "q".into(),
            options: vec!["a".into()],
            selected: 0,
            menu: None,
            reply: tx,
        });
        s.on_key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &cmd_tx,
        );
        assert!(matches!(cmd_rx.try_recv().unwrap(), Command::Exit));
    }

    #[test]
    fn dropping_approval_clears_the_pane() {
        let screen = Arc::new(Mutex::new(screen()));
        {
            let mut s = lock(&screen);
            let (tx, _rx) = oneshot::channel();
            s.approval = Some(PendingApproval {
                title: "t".into(),
                lines: Vec::new(),
                prewrapped: false,
                scroll: 0,
                rule: None,
                save_rule: None,
                trust_session: false,
                origin: None,
                note: String::new(),
                noting: false,
                selected: None,
                review: None,
                reply: tx,
            });
        }
        drop(ClearApproval(Arc::clone(&screen)));
        assert!(lock(&screen).approval.is_none());
    }

    #[test]
    fn clip_width_restores_sgr_reset() {
        let painted = format!("\x1b[38;2;138;138;138m{}\x1b[0m", "m".repeat(40));
        let clipped = clip_width(&painted, 12);
        assert!(clipped.contains("\x1b[0m"), "{clipped:?}");
        assert!(visible_width(&clipped) <= 12, "{}", visible_width(&clipped));
        assert_eq!(clip_width("plain", 10), "plain");
    }

    #[test]
    fn list_rows_drop_terminal_controls() {
        let row = list_row("helper\u{1b}]52;c;eA==\u{7}ok", 80);
        assert!(!row.contains("52;c"), "{row}");
        let plain = super::super::render::strip_ansi(&row);
        assert!(plain.contains("helper") && plain.contains("ok"), "{plain}");
    }

    #[test]
    fn narrow_footer_stays_in_width_and_resets() {
        let mut s = screen();
        s.width = 20;
        s.footer.model = "gpt-5.6-sol-high\u{1b}[31m".into();
        s.footer.effort = Some("medium".into());
        s.footer.provider = "codex".into();
        s.footer.sandbox = "workspace-write".into();
        s.footer.cwd = "/home/someone/very/long".into();
        let line = s.footer_line();
        assert!(
            visible_width(&line) <= 20,
            "{} {line:?}",
            visible_width(&line)
        );
        assert!(line.contains("\x1b[0m"), "{line:?}");
        assert!(!line.contains("[31m"), "{line:?}");
    }

    #[test]
    fn choosing_a_model_asks_for_its_effort_first() {
        let mut s = screen();
        s.height = 40;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let model = |model: &str, efforts: &[&str]| ModelChoice {
            provider: "openai".into(),
            model: model.into(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            ..Default::default()
        };
        let choices = vec![model("thinker", &["low", "high"]), model("plain", &[])];
        let press = |s: &mut Screen, code| s.on_key(KeyEvent::new(code, KeyModifiers::NONE), &tx);
        s.show_models(choices.clone(), Vec::new(), "");
        press(&mut s, KeyCode::Enter);
        let shown = super::super::render::strip_ansi(&s.pane().0.join("\n"));
        assert!(
            shown.contains("Reasoning effort") && shown.contains("thinker"),
            "{shown}"
        );
        assert!(rx.try_recv().is_err());
        // Esc returns to the list, not out of it.
        press(&mut s, KeyCode::Esc);
        assert!(s.menu.is_some());
        press(&mut s, KeyCode::Enter);
        press(&mut s, KeyCode::Down);
        press(&mut s, KeyCode::Enter);
        let Ok(Command::SetModel(c, options)) = rx.try_recv() else {
            panic!("no model was chosen");
        };
        assert_eq!(
            (c.model.as_str(), options.effort.as_deref()),
            ("thinker", Some("low"))
        );
        assert!(s.menu.is_none());

        // Nothing to choose: used at once.
        s.show_models(choices, Vec::new(), "plain");
        press(&mut s, KeyCode::Enter);
        assert!(matches!(rx.try_recv(), Ok(Command::SetModel(c, _)) if c.model == "plain"));
    }

    #[test]
    fn model_menu_labels_are_sanitized() {
        let mut s = screen();
        s.width = 60;
        s.height = 40;
        s.menu = Some(ModelMenu {
            choices: vec![ModelChoice {
                provider: "openai".into(),
                model: "evil\u{1b}]52;c;eA==\u{7}model".into(),
                ..Default::default()
            }],
            tabs: vec!["All".into()],
            tab: 0,
            filter: String::new(),
            selected: 0,
            loading: false,
            warnings: Vec::new(),
            steps: None,
        });
        let (rows, _, _) = s.pane();
        let joined = rows.join("\n");
        assert!(!joined.contains("]52"), "{joined}");
        assert!(
            rows.iter()
                .any(|r| super::super::render::strip_ansi(r).contains("evilmodel")),
            "{rows:?}"
        );
    }

    #[test]
    fn waiting_messages_are_saved_and_come_back() {
        use crate::session::history::saved_queue;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let image = || crate::types::Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let mut s = screen();
        s.session = Some(path.clone());
        s.attach(image(), "a.png");
        s.queue
            .push((Queued::FollowUp, "look at [Image #1]".into()));
        s.queue.push((Queued::FollowUp, "/compact".into()));
        s.queue.push((Queued::FollowUp, "then this".into()));
        s.save_queue();
        let saved = saved_queue(&path);
        assert_eq!(saved.len(), 2, "commands are not kept");
        assert_eq!(saved[0].images.len(), 1);
        // Closing empties the queue but not the file.
        s.closing = true;
        s.queue.clear();
        s.save_queue();
        assert_eq!(saved_queue(&path).len(), 2);

        // The image number is taken in the new window: the saved one moves.
        let mut s = screen();
        s.attach(image(), "other.png");
        s.restore(saved);
        assert_eq!(
            s.editor.text(),
            "look at [Image #2]\n\nthen this\n\n[Image #1] "
        );
        assert_eq!(s.attachments.len(), 2);

        // Taking the queue for the next turn removes the file.
        s.session = Some(path.clone());
        s.queue_saved = 2;
        s.queue.push((Queued::FollowUp, "go".into()));
        assert_eq!(s.take_queue(), ["go"]);
        assert!(saved_queue(&path).is_empty());
    }

    #[test]
    fn composer_images_queue_and_file_picker() {
        let mut s = screen();
        let (tx, _rx) = mpsc::unbounded_channel();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let img = || crate::types::Image {
            media_type: "image/png".into(),
            data: String::new(),
        };
        // Images are tokens in the text; deleting a token drops its image.
        s.attach(img(), "a.png");
        s.attach(img(), "b.png");
        assert_eq!(s.editor.text(), "[Image #1] [Image #2] ");
        s.on_key(key(KeyCode::Backspace), &tx);
        s.on_key(key(KeyCode::Backspace), &tx);
        assert_eq!(s.attachments.iter().map(|a| a.id).collect::<Vec<_>>(), [1]);
        s.attach(img(), "c.png");
        assert_eq!(s.editor.text(), "[Image #1] [Image #2] ");
        assert_eq!(s.detach(1).map(|a| a.label).as_deref(), Some("a.png"));
        assert_eq!(s.editor.text(), "[Image #2]");
        s.on_key(key(KeyCode::Enter), &tx);
        assert_eq!(s.attachments.len(), 1, "sent with the message");

        // A dragged image file is attached; in a command its path is text.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("my shot.png");
        std::fs::write(&file, b"\x89PNG\r\n\x1a\n\0\0").unwrap();
        let dragged = format!("'{}' ", file.display());
        s.attachments.clear();
        s.editor.set_text("");
        s.paste(&dragged);
        assert_eq!(s.editor.text(), "[Image #1] ");
        assert_eq!(s.attachments[0].label, "my shot.png");
        s.attachments.clear();
        s.editor.set_text("!file ");
        s.paste(&dragged);
        assert!(s.attachments.is_empty() && s.editor.text().contains("my shot.png"));
        s.editor.set_text("");

        // Alt+Up takes queued messages back one at a time, newest first.
        s.queue = vec![
            (Queued::Steer, "one".into()),
            (Queued::FollowUp, "two".into()),
        ];
        let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        s.on_key(alt_up, &tx);
        assert_eq!((s.editor.text().as_str(), s.queue.len()), ("two", 1));
        s.on_key(alt_up, &tx);
        assert_eq!(s.editor.text(), "one\n\ntwo");
        assert!(s.queue.is_empty());

        // `@` opens the file picker; Tab inserts the pick, Esc closes it.
        s.files = Some(vec!["README.md".into(), "src/main.rs".into()]);
        s.editor.set_text("open @mai");
        assert_eq!(s.file_matches().unwrap()[0].path, "src/main.rs");
        s.on_key(key(KeyCode::Tab), &tx);
        assert_eq!(s.editor.text(), "open @src/main.rs ");
        // On a folder Tab goes in, and Enter takes the folder itself.
        s.files = Some(vec!["src/".into(), "src/main.rs".into()]);
        s.editor.set_text("@sr");
        s.on_key(key(KeyCode::Tab), &tx);
        assert_eq!(s.editor.text(), "@src/");
        assert_eq!(s.file_matches().unwrap()[0].path, "src/main.rs");
        s.editor.set_text("@sr");
        s.on_key(key(KeyCode::Enter), &tx);
        assert_eq!(s.editor.text(), "@src/ ");
        s.files = Some(vec!["README.md".into(), "src/main.rs".into()]);
        s.editor.set_text("@r");
        s.on_key(key(KeyCode::Down), &tx);
        assert_eq!(s.file_selected, 1);
        s.on_key(key(KeyCode::Esc), &tx);
        assert_eq!(s.file_matches(), None);
        s.on_key(key(KeyCode::Char('e')), &tx);
        assert_eq!(s.file_matches(), None, "stays closed for this word");
        s.on_key(key(KeyCode::Char(' ')), &tx);
        s.on_key(key(KeyCode::Char('@')), &tx);
        assert!(s.file_matches().is_some());
        s.on_key(key(KeyCode::Enter), &tx);
        assert_eq!(s.editor.text(), "@re @README.md ");
    }
}
