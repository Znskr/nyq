//! The full transcript viewer (Ctrl+O): a full-screen, scrollable view of
//! the whole conversation with expanded tool output and search. The `Log`
//! records what the inline UI shows, with full tool outputs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use nu_ansi_term::{Color, Style};
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

use super::chrome::{self, Mark};
use super::render::{
    looks_like_diff, numbered_diff, sanitize_text, strip_ansi, truncate, visible_width, wrap_row,
    Markdown,
};
use super::statusline::tokens;
use super::theme::{fg, on, BRIGHT, FAINT, GRAY, MID, RED, YELLOW};
use crate::session::history::Stored;
use crate::types::Item;

/// Tool output kept per call.
const MAX_OUTPUT: usize = 256 * 1024;
/// Output rows per tool call in the compact view.
const COMPACT_ROWS: usize = 3;

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    User(String),
    Assistant(String),
    Reasoning(String),
    Tool {
        name: String,
        summary: String,
        output: Option<String>,
        display: Option<String>,
        is_error: bool,
        took: Option<Duration>,
    },
    Info(String),
    /// A model call: when it finished, the model, its time and tokens.
    Call(String),
    /// A model call that failed.
    Failed(String),
}

/// The entry for a model call's record (see `crate::events`), if it has one.
pub fn call_entry(kind: &str, r: &Value, at: DateTime<Local>) -> Option<Entry> {
    let took = || chrome::elapsed(Duration::from_millis(r["ms"].as_u64().unwrap_or(0)));
    let error = || r["error"].as_str().unwrap_or("no reason given").to_string();
    let tries = r["attempts"].as_u64().unwrap_or(1);
    let day = if at.date_naive() == Local::now().date_naive() {
        ""
    } else {
        "%Y-%m-%d "
    };
    let mut facts = vec![at.format(&format!("{day}%H:%M:%S")).to_string()];
    Some(match kind {
        "model_response" => {
            facts.extend(r["model"].as_str().map(str::to_string));
            facts.push(took());
            if let Some(n) = r["input_tokens"].as_u64() {
                let cached = match r["cached_tokens"].as_u64() {
                    Some(c) if c > 0 => format!(" ({} cached)", tokens(c)),
                    _ => String::new(),
                };
                facts.push(format!("{} in{cached}", tokens(n)));
            }
            if let Some(n) = r["output_tokens"].as_u64() {
                facts.push(format!("{} out", tokens(n)));
            }
            if tries > 1 {
                facts.push(format!("try {tries}"));
            }
            if r["truncated"] == true {
                facts.push("cut off at the output limit".into());
            }
            Entry::Call(facts.join(" · "))
        }
        "model_cancelled" => {
            facts.push(format!("model call stopped after {}", took()));
            Entry::Call(facts.join(" · "))
        }
        "model_retry" => Entry::Failed(format!("Model call failed, sent again: {}", error())),
        "model_error" => Entry::Failed(format!(
            "Model call failed after {}{}: {}",
            took(),
            if tries > 1 {
                format!(" and {tries} tries")
            } else {
                String::new()
            },
            error()
        )),
        _ => return None,
    })
}

/// The entries of a saved transcript, with the model calls and tool times its
/// events tell about, up to the one at `end`. Sessions of older versions have
/// no such events.
pub fn saved(parts: &[Vec<Stored>], events: &[Value], end: Option<u64>) -> Vec<Entry> {
    let root = || events.iter().filter(|r| r["agent"] == "root");
    let took: HashMap<&str, u64> = root()
        .filter(|r| r["kind"] == "tool_end")
        .filter_map(|r| Some((r["call_id"].as_str()?, r["ms"].as_u64()?)))
        .collect();
    let first = parts.iter().flatten().next().map_or(0, |s| s.at);
    let mut calls = root()
        .filter_map(|r| {
            let at = r["at"].as_u64()?;
            let ts = r["ts"].as_str()?.parse::<DateTime<Local>>().ok()?;
            Some((at, call_entry(r["kind"].as_str()?, r, ts)?))
        })
        .filter(|(at, _)| *at > first && end.is_none_or(|end| *at <= end))
        .peekable();
    let mut log = Log::default();
    let mut ids: HashMap<&str, usize> = HashMap::new();
    // Calls whose text is being passed: their line comes after it, and
    // before the tools they called.
    let mut due: Vec<Entry> = Vec::new();
    for s in parts.iter().flatten() {
        let text = matches!(s.item, Item::Assistant { .. } | Item::Reasoning { .. });
        let new: Vec<Entry> =
            std::iter::from_fn(|| calls.next_if(|(at, _)| *at <= s.at).map(|c| c.1)).collect();
        if !text || !new.is_empty() {
            due.drain(..).for_each(|e| log.push(e));
        }
        due.extend(new);
        if !text {
            due.drain(..).for_each(|e| log.push(e));
        }
        match &s.item {
            Item::User { text, .. } => log.user(text),
            Item::Assistant { text } => log.push(Entry::Assistant(text.clone())),
            Item::Reasoning { summary, .. } if !summary.trim().is_empty() => {
                log.push(Entry::Reasoning(summary.clone()))
            }
            Item::Reasoning { .. } => {}
            Item::ToolCall {
                id,
                name,
                arguments,
            } => {
                ids.insert(id, log.entries.len());
                log.tool_start(name, &super::args_digest(arguments));
            }
            Item::ToolResult {
                id,
                output: text,
                is_error: failed,
                ..
            } => {
                let entry = ids.get(id.as_str()).map(|i| &mut log.entries[*i]);
                if let Some(Entry::Tool {
                    output,
                    is_error,
                    took: time,
                    ..
                }) = entry
                {
                    *output = Some(capped(text));
                    *is_error = *failed;
                    *time = took.get(id.as_str()).copied().map(Duration::from_millis);
                }
            }
            Item::Compaction { .. } => log.info("(earlier conversation compacted)"),
        }
    }
    due.into_iter().for_each(|e| log.push(e));
    calls.for_each(|(_, e)| log.push(e));
    log.entries
}

/// Everything shown in this session, for the viewer.
#[derive(Default)]
pub struct Log {
    pub entries: Vec<Entry>,
    /// Bumped on every change, so an open viewer knows to re-render.
    pub version: u64,
    /// The last entry is still streaming.
    open: bool,
    /// Where turns before the first entry are saved, and in how many parts.
    earlier: Option<(PathBuf, usize)>,
}

fn capped(s: &str) -> String {
    if s.len() <= MAX_OUTPUT {
        return s.to_string();
    }
    let mut cut = MAX_OUTPUT;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n… [{} more bytes]", &s[..cut], s.len() - cut)
}

impl Log {
    pub fn push(&mut self, e: Entry) {
        self.open = false;
        self.entries.push(e);
        self.version += 1;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.open = false;
        self.earlier = None;
        self.version += 1;
    }

    /// Show a resumed session: `entries` are the parts from `from` on.
    pub fn resume(&mut self, session: &Path, from: usize, entries: Vec<Entry>) {
        self.entries = entries;
        self.open = false;
        self.earlier = (from > 0).then(|| (session.to_path_buf(), from));
        self.version += 1;
    }

    /// Put the turns before the ones shown in front, back to the compaction
    /// before them. False when there are none.
    pub fn load_earlier(&mut self) -> Result<bool, String> {
        let Some((path, from)) = self.earlier.clone() else {
            return Ok(false);
        };
        let failed = |e| format!("Earlier turns could not be loaded: {e}");
        let history = crate::session::history::read(&path).map_err(|e| failed(format!("{e:#}")))?;
        let part = history
            .parts
            .get(from - 1)
            .ok_or_else(|| failed("the session changed".into()))?;
        let events = crate::events::tail(&path, usize::MAX);
        let end = history.parts.get(from).and_then(|p| p.first());
        let mut entries = saved(std::slice::from_ref(part), &events, end.map(|s| s.at));
        entries.append(&mut self.entries);
        self.entries = entries;
        self.earlier = (from > 1).then(|| (path, from - 1));
        self.version += 1;
        if history.damaged > 0 {
            return Err("Some turns are damaged and left out; see nyq doctor sessions".into());
        }
        Ok(true)
    }

    pub fn user(&mut self, text: &str) {
        self.push(Entry::User(text.to_string()));
    }

    pub fn info(&mut self, text: &str) {
        self.push(Entry::Info(text.to_string()));
    }

    /// Streamed or whole assistant text (`reasoning`: model thinking).
    pub fn text(&mut self, delta: &str, reasoning: bool) {
        self.version += 1;
        if self.open {
            match (self.entries.last_mut(), reasoning) {
                (Some(Entry::Assistant(t)), false) | (Some(Entry::Reasoning(t)), true) => {
                    return t.push_str(delta)
                }
                _ => {}
            }
        }
        self.push(if reasoning {
            Entry::Reasoning(delta.into())
        } else {
            Entry::Assistant(delta.into())
        });
        self.open = true;
    }

    /// The streaming message is complete.
    pub fn end_message(&mut self) {
        self.open = false;
    }

    pub fn tool_start(&mut self, name: &str, summary: &str) {
        self.push(Entry::Tool {
            name: name.into(),
            summary: summary.into(),
            output: None,
            display: None,
            is_error: false,
            took: None,
        });
    }

    /// Attach a result to the latest tool call still waiting for one.
    pub fn tool_end(
        &mut self,
        content: &str,
        display: Option<&str>,
        is_error: bool,
        took: Option<Duration>,
    ) {
        self.version += 1;
        let pending = self
            .entries
            .iter_mut()
            .rev()
            .find(|e| matches!(e, Entry::Tool { output: None, .. }));
        if let Some(Entry::Tool {
            output,
            display: d,
            is_error: err,
            took: t,
            ..
        }) = pending
        {
            *t = took;
            *output = Some(capped(content));
            *d = display.map(capped);
            *err = is_error;
        }
    }
}

fn paint(style: Style, s: &str) -> String {
    if s.is_empty() {
        String::new()
    } else {
        style.paint(s).to_string()
    }
}

/// Hard-wrap plain text to `width` columns.
fn wrap(s: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut w = 0;
    for c in s.chars() {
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

/// Rows for `text` behind `lead` (first row) / `cont` (the rest), each `style`d.
fn block(rows: &mut Vec<String>, text: &str, width: usize, lead: &str, cont: &str, style: Style) {
    let room = width.saturating_sub(visible_width(lead)).max(1);
    let mut first = true;
    for line in sanitize_text(text).lines() {
        for piece in wrap(line, room) {
            let prefix = if first { lead } else { cont };
            first = false;
            rows.push(format!("{prefix}{}", paint(style, &piece)));
        }
    }
}

/// At most `max` of `rows`, with a note saying how many were left out.
fn cap(rows: &mut Vec<String>, from: usize, max: usize, bar: &str) {
    let n = rows.len() - from;
    if n > max {
        rows.truncate(from + max);
        rows.push(format!(
            "{bar}{}",
            paint(fg(FAINT), &format!("… {} more lines", n - max))
        ));
    }
}

/// Render the whole log at `width` columns. `compact` folds reasoning to one
/// line and tool output to a few rows.
pub fn render(entries: &[Entry], width: usize, compact: bool) -> Vec<String> {
    let mut rows = Vec::new();
    for e in entries {
        if !rows.is_empty() {
            rows.push(String::new());
        }
        match e {
            Entry::User(t) => {
                if chrome::fancy() {
                    let lead = format!("{} ", paint(fg(chrome::ACCENT).bold(), "›"));
                    block(&mut rows, t.trim(), width, &lead, "  ", fg(BRIGHT).bold());
                } else {
                    let bar = paint(fg(BRIGHT), "┃ ");
                    block(&mut rows, t.trim(), width, &bar, &bar, Style::new().bold());
                }
            }
            Entry::Assistant(t) => {
                let mut md = Markdown::default();
                for line in sanitize_text(t.trim()).lines() {
                    rows.extend(wrap_row(&format!("  {}", md.line(line, true)), width));
                }
            }
            Entry::Reasoning(t) if compact => {
                let first = t
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("")
                    .trim_matches('*');
                let line = sanitize_text(&format!("• Thought · {first}"));
                rows.push(paint(fg(GRAY).italic(), &truncate(&line, width)));
            }
            Entry::Reasoning(t) => {
                rows.push(paint(fg(GRAY).italic(), "• Thinking"));
                block(&mut rows, t.trim(), width, "  ", "  ", fg(GRAY).italic());
            }
            Entry::Tool {
                name,
                summary,
                output,
                display,
                is_error,
                took,
            } => {
                let mark = match (output, is_error) {
                    (None, _) => Mark::Running,
                    (Some(_), true) => Mark::Failed,
                    (Some(_), false) => Mark::Ok,
                };
                let lead = if chrome::fancy() {
                    chrome::mark(mark, 0)
                } else {
                    paint(fg(if *is_error { RED } else { BRIGHT }), "●")
                };
                let head = format!(
                    "{lead} {}",
                    paint(fg(if *is_error { RED } else { BRIGHT }), name)
                );
                let summary = sanitize_text(summary).replace('\n', " ");
                let took = took.map_or(String::new(), |t| format!("  {}", chrome::elapsed(t)));
                let room = width.saturating_sub(visible_width(&head) + took.len() + 1);
                rows.push(format!(
                    "{head} {}{}",
                    paint(fg(GRAY), &truncate(&summary, room)),
                    paint(fg(FAINT), &took)
                ));
                let bar = paint(fg(FAINT), "  │ ");
                let from = rows.len();
                match (display.as_deref().filter(|d| looks_like_diff(d)), output) {
                    (Some(d), _) => {
                        rows.extend(numbered_diff(&sanitize_text(d), true, width, &bar));
                        if compact {
                            cap(&mut rows, from, COMPACT_ROWS * 4, &bar);
                        }
                    }
                    (None, Some(o)) if !o.trim().is_empty() => {
                        block(
                            &mut rows,
                            o.trim_end(),
                            width,
                            &bar,
                            &bar,
                            fg(if *is_error { RED } else { GRAY }),
                        );
                        if compact {
                            cap(&mut rows, from, COMPACT_ROWS, &bar);
                        }
                    }
                    (None, Some(_)) => {
                        rows.push(format!("{bar}{}", paint(fg(FAINT), "(no output)")))
                    }
                    (None, None) => rows.push(format!("{bar}{}", paint(fg(FAINT), "(running…)"))),
                }
            }
            Entry::Info(t) => block(&mut rows, t, width, "", "", fg(GRAY)),
            Entry::Call(t) => block(&mut rows, t, width, "  ", "  ", fg(FAINT)),
            Entry::Failed(t) => {
                let lead = if chrome::fancy() {
                    chrome::mark(Mark::Failed, 0)
                } else {
                    paint(fg(RED), "●")
                };
                block(&mut rows, t, width, &format!("{lead} "), "  ", fg(RED));
            }
        }
    }
    rows
}

/// Rows whose text contains `query` (case-insensitive).
pub fn find_matches(plain: &[String], query: &str) -> Vec<usize> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    plain
        .iter()
        .enumerate()
        .filter(|(_, r)| r.contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// `row` (plain) with every occurrence of `query` highlighted.
fn highlight(row: &str, query: &str, current: bool) -> String {
    let lower = row.to_lowercase();
    let q = query.to_lowercase();
    let hit = if current {
        on(fg(Color::Black), YELLOW)
    } else {
        Style::new().reverse()
    };
    if q.is_empty() || lower.len() != row.len() {
        return paint(hit, row);
    }
    let mut out = String::new();
    let mut at = 0;
    while let Some(i) = lower[at..].find(&q) {
        let start = at + i;
        out.push_str(&paint(fg(MID), &row[at..start]));
        out.push_str(&paint(hit, &row[start..start + q.len()]));
        at = start + q.len();
    }
    out.push_str(&paint(fg(MID), &row[at..]));
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Stay,
    Close,
}

pub struct Viewer {
    rows: Vec<String>,
    /// Lowercased plain text of each row, for search.
    plain: Vec<String>,
    pub top: usize,
    width: usize,
    height: usize,
    version: u64,
    /// Reasoning and tool output folded (←), or everything (→).
    compact: bool,
    compact_shown: bool,
    /// The search being typed after `/`.
    typing: Option<String>,
    query: String,
    matches: Vec<usize>,
    current: usize,
    message: Option<String>,
    /// Turns before the first row can be loaded, and were asked for.
    earlier: bool,
    wanted: bool,
}

impl Viewer {
    pub fn new(log: &Log, width: usize, height: usize) -> Self {
        let mut v = Viewer {
            rows: Vec::new(),
            plain: Vec::new(),
            top: 0,
            width: 0,
            height,
            version: u64::MAX,
            compact: false,
            compact_shown: false,
            typing: None,
            query: String::new(),
            matches: Vec::new(),
            current: 0,
            message: None,
            earlier: false,
            wanted: false,
        };
        v.refresh(log, width, height);
        v.top = v.max_top();
        v
    }

    fn body(&self) -> usize {
        self.height.saturating_sub(2).max(1)
    }

    fn max_top(&self) -> usize {
        self.rows.len().saturating_sub(self.body())
    }

    /// Re-render when the log or the size changed; follows the end if it was there.
    pub fn refresh(&mut self, log: &Log, width: usize, height: usize) -> bool {
        if log.version == self.version
            && width == self.width
            && height == self.height
            && self.compact == self.compact_shown
        {
            return false;
        }
        let at_end = self.top >= self.max_top();
        self.rows = render(&log.entries, width.max(1), self.compact);
        self.compact_shown = self.compact;
        self.plain = self
            .rows
            .iter()
            .map(|r| strip_ansi(r).to_lowercase())
            .collect();
        self.width = width;
        self.height = height;
        self.version = log.version;
        self.earlier = log.earlier.is_some();
        self.matches = find_matches(&self.plain, &self.query);
        self.current = self.current.min(self.matches.len().saturating_sub(1));
        self.top = if at_end {
            self.max_top()
        } else {
            self.top.min(self.max_top())
        };
        true
    }

    /// Mouse wheel: three rows per notch.
    pub fn wheel(&mut self, up: bool) {
        self.scroll(if up { -3 } else { 3 });
    }

    /// Whether a key went past the top since the last call, with earlier
    /// turns to load there.
    pub fn wants_earlier(&mut self) -> bool {
        std::mem::take(&mut self.wanted) && self.earlier
    }

    /// The log got earlier entries in front: keep the same rows in view, and
    /// say what went wrong, if anything did.
    pub fn loaded_earlier(&mut self, log: &Log, problem: Option<String>) {
        let below = self.rows.len() - self.top;
        self.refresh(log, self.width, self.height);
        self.top = self.rows.len().saturating_sub(below);
        self.message = problem;
    }

    fn scroll(&mut self, delta: isize) {
        self.wanted |= delta < 0 && self.top == 0;
        self.top = (self.top as isize + delta).clamp(0, self.max_top() as isize) as usize;
    }

    /// Show match `i` (wrapping), a few rows below the top.
    fn jump(&mut self, i: usize) {
        if self.matches.is_empty() {
            self.message = Some(format!("No matches for \"{}\"", self.query));
            return;
        }
        self.current = i % self.matches.len();
        self.top = self.matches[self.current]
            .saturating_sub(self.body() / 3)
            .min(self.max_top());
        self.message = None;
    }

    /// Whether the search query is being typed.
    pub fn searching(&self) -> bool {
        self.typing.is_some()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(t) = &mut self.typing {
            match key.code {
                KeyCode::Esc => self.typing = None,
                KeyCode::Enter => {
                    self.query = self.typing.take().unwrap_or_default();
                    self.matches = find_matches(&self.plain, &self.query);
                    if self.query.is_empty() {
                        self.message = None;
                    } else {
                        // The first match at or after the top of the screen.
                        let first = self
                            .matches
                            .iter()
                            .position(|&r| r >= self.top)
                            .unwrap_or(0);
                        self.jump(first);
                    }
                }
                KeyCode::Backspace => {
                    t.pop();
                }
                KeyCode::Char('c') if ctrl => self.typing = None,
                KeyCode::Char(c) if !ctrl => t.push(c),
                _ => {}
            }
            return Action::Stay;
        }
        let page = self.body().saturating_sub(1).max(1) as isize;
        self.message = None;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::Close,
            KeyCode::Char('o' | 'c' | 't') if ctrl => return Action::Close,
            KeyCode::Char('f') if ctrl => self.typing = Some(String::new()),
            KeyCode::Char('/') => self.typing = Some(String::new()),
            KeyCode::Char('n') if !self.query.is_empty() => self.jump(self.current + 1),
            KeyCode::Char('N') if !self.query.is_empty() => {
                self.jump(self.current + self.matches.len().max(1) - 1)
            }
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Enter => self.scroll(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(page),
            KeyCode::Char('u') if ctrl => self.scroll(-page / 2),
            KeyCode::Char('d') if ctrl => self.scroll(page / 2),
            KeyCode::Left => self.compact = true,
            KeyCode::Right => self.compact = false,
            KeyCode::Tab => self.compact = !self.compact,
            KeyCode::Home | KeyCode::Char('g') => {
                self.wanted |= self.top == 0;
                self.top = 0;
            }
            KeyCode::End | KeyCode::Char('G') => self.top = self.max_top(),
            _ => {}
        }
        Action::Stay
    }

    /// Exactly `height` rows: header, body, key hints.
    pub fn frame(&self) -> Vec<String> {
        let w = self.width.max(1);
        let body = self.body();
        let end = (self.top + body).min(self.rows.len());
        let range = if self.rows.is_empty() {
            "empty".to_string()
        } else {
            format!("{}–{} of {}", self.top + 1, end, self.rows.len())
        };
        let view = if self.compact { "compact" } else { "full" };
        let mut head = format!(
            "{} {}",
            paint(fg(BRIGHT).bold(), "Transcript"),
            paint(fg(GRAY), &format!("{view} · {range}"))
        );
        if self.earlier && self.top == 0 {
            let hint = "  · ↑ loads earlier turns";
            head.push_str(&paint(
                fg(GRAY),
                &truncate(hint, w.saturating_sub(visible_width(&head))),
            ));
        }
        if !self.query.is_empty() {
            let pos = if self.matches.is_empty() {
                "no matches".into()
            } else {
                format!("{}/{}", self.current + 1, self.matches.len())
            };
            head.push_str(&paint(
                fg(GRAY),
                &format!("  /{} {pos}", truncate(&self.query, 30)),
            ));
        }
        let mut out = vec![head];
        let current_row = self.matches.get(self.current).copied();
        for i in self.top..self.top + body {
            let row = match self.rows.get(i) {
                Some(_) if !self.query.is_empty() && self.matches.binary_search(&i).is_ok() => {
                    highlight(
                        &strip_ansi(&self.rows[i]),
                        &self.query,
                        Some(i) == current_row,
                    )
                }
                Some(r) => r.clone(),
                None => String::new(),
            };
            out.push(if visible_width(&row) > w {
                format!("{}\x1b[0m", truncate(&strip_ansi(&row), w))
            } else {
                row
            });
        }
        let hints: &[(&str, &str)] = &[
            ("↑↓", "Scroll"),
            ("PgUp/PgDn", "Page"),
            ("Home/End", "Jump"),
            ("←→", "Compact/Full"),
            ("/", "Search"),
            ("n/N", "Next"),
            ("q", "Close"),
        ];
        let footer = match (&self.typing, &self.message) {
            (Some(t), _) => format!(
                "{}{}{}",
                paint(fg(BRIGHT), "/"),
                paint(fg(MID), t),
                paint(fg(FAINT), "  Enter Find · Esc Cancel")
            ),
            (None, Some(m)) => paint(fg(YELLOW), m),
            (None, None) => hints
                .iter()
                .map(|(k, a)| format!("{} {}", paint(fg(BRIGHT), k), paint(fg(GRAY), a)))
                .collect::<Vec<_>>()
                .join("   "),
        };
        out.push(footer);
        out.truncate(self.height.max(1));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn log() -> Log {
        let mut log = Log::default();
        log.user("find the bug");
        log.text("Thinking about ", true);
        log.text("it", true);
        log.end_message();
        log.text("Looking at **main**.\n", false);
        log.text("Done.", false);
        log.end_message();
        log.tool_start("bash", "cargo test");
        log.tool_end("line one\nNEEDLE here\nline three", None, false, None);
        log.tool_start("read_file", "src/lib.rs");
        log.tool_end("fn x() {}", None, false, None);
        for i in 0..40 {
            log.info(&format!("filler {i}"));
        }
        log.info("another needle at the end");
        log
    }

    #[test]
    fn log_merges_streams_and_pairs_results() {
        let l = log();
        assert_eq!(l.entries[1], Entry::Reasoning("Thinking about it".into()));
        assert_eq!(
            l.entries[2],
            Entry::Assistant("Looking at **main**.\nDone.".into())
        );
        let Entry::Tool { output, .. } = &l.entries[3] else {
            panic!()
        };
        assert!(output.as_deref().unwrap().contains("NEEDLE"));
        let Entry::Tool { name, output, .. } = &l.entries[4] else {
            panic!()
        };
        assert_eq!(
            (name.as_str(), output.as_deref()),
            ("read_file", Some("fn x() {}"))
        );
    }

    #[test]
    fn rendering_expands_tool_output() {
        let rows: Vec<String> = render(&log().entries, 40, false)
            .iter()
            .map(|r| strip_ansi(r))
            .collect();
        assert!(rows.iter().any(|r| r == "› find the bug"), "{rows:?}");
        assert!(rows.iter().any(|r| r == "✓ bash cargo test"), "{rows:?}");
        assert!(rows.iter().any(|r| r == "  │ NEEDLE here"), "{rows:?}");
        assert!(
            rows.iter().any(|r| r.contains("Looking at main.")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|r| r == "  Thinking about it"), "{rows:?}");
        assert!(render(&log().entries, 20, false)
            .iter()
            .all(|r| visible_width(r) <= 20));
        // Long assistant lines wrap with their styling.
        let mut l = Log::default();
        l.text("**bold words that go on and on** and on", false);
        let rows = render(&l.entries, 20, false);
        assert!(
            rows.len() > 1 && rows.iter().all(|r| visible_width(r) <= 20),
            "{rows:?}"
        );
        assert!(rows[1].contains("\x1b[1m"), "{rows:?}");
    }

    #[test]
    fn search_finds_and_cycles() {
        let l = log();
        let mut v = Viewer::new(&l, 60, 10);
        assert_eq!(v.top, v.max_top(), "opens at the end");
        assert_eq!(v.frame().len(), 10);
        v.on_key(key(KeyCode::Home));
        assert_eq!(v.top, 0);
        v.on_key(key(KeyCode::Char('/')));
        for c in "needle".chars() {
            v.on_key(key(KeyCode::Char(c)));
        }
        assert!(strip_ansi(v.frame().last().unwrap()).contains("/needle"));
        v.on_key(key(KeyCode::Enter));
        assert_eq!(v.matches.len(), 2);
        let first = v.matches[0];
        assert!(v.top <= first && first < v.top + v.body());
        assert!(strip_ansi(&v.frame()[0]).contains("1/2"));
        v.on_key(key(KeyCode::Char('n')));
        assert_eq!(v.current, 1);
        assert!(v.top <= v.matches[1] && v.matches[1] < v.top + v.body());
        v.on_key(key(KeyCode::Char('n')));
        assert_eq!(v.current, 0, "wraps around");
        v.on_key(key(KeyCode::Char('N')));
        assert_eq!(v.current, 1);
        assert_eq!(find_matches(&v.plain, "NEEDLE"), v.matches);
        assert!(find_matches(&v.plain, "").is_empty());
        v.on_key(key(KeyCode::Char('/')));
        v.on_key(key(KeyCode::Char('z')));
        v.on_key(key(KeyCode::Char('z')));
        v.on_key(key(KeyCode::Char('q')));
        v.on_key(key(KeyCode::Enter));
        assert!(v.matches.is_empty());
        assert!(strip_ansi(v.frame().last().unwrap()).contains("No matches"));
        assert_eq!(v.on_key(key(KeyCode::Char('q'))), Action::Close);
    }

    #[test]
    fn paging_and_following() {
        let mut l = log();
        let mut v = Viewer::new(&l, 60, 10);
        v.on_key(key(KeyCode::Home));
        v.on_key(key(KeyCode::PageDown));
        assert_eq!(v.top, 7);
        v.on_key(key(KeyCode::PageUp));
        assert_eq!(v.top, 0);
        v.on_key(key(KeyCode::End));
        l.info("new line");
        assert!(v.refresh(&l, 60, 10));
        assert_eq!(v.top, v.max_top(), "follows new output at the end");
        assert!(!v.refresh(&l, 60, 10));
        assert_eq!(
            v.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Action::Close
        );
    }

    #[test]
    fn a_saved_session_shows_its_calls_and_loads_earlier_turns() {
        use crate::types::Item;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let mut s = crate::session::Session::create(dir.path(), Path::new("/w"), "m").unwrap();
        let trace = crate::events::Trace {
            path: crate::events::path_for(&s.path),
            agent: "root".into(),
            parent_call: None,
        };
        let say = |text: &str| Item::Assistant { text: text.into() };
        let call = |s: &crate::session::Session, kind, mut fields: Value| {
            fields["at"] = json!(std::fs::metadata(&s.path).unwrap().len());
            crate::events::record(&trace, kind, fields);
        };
        let usage = json!({"ms": 1200, "model": "big", "input_tokens": 1500,
            "cached_tokens": 1000, "output_tokens": 7, "attempts": 2});
        s.append(&Item::user("one")).unwrap();
        call(&s, "model_retry", json!({"error": "overloaded\u{1b}[2J"}));
        call(&s, "model_response", usage.clone());
        s.append(&say("looking")).unwrap();
        s.append(&Item::ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: "{\"command\":\"ls\"}".into(),
        })
        .unwrap();
        crate::events::record(&trace, "tool_end", json!({"call_id": "c", "ms": 2500}));
        s.append(&Item::ToolResult {
            id: "c".into(),
            output: "a.txt".into(),
            is_error: false,
            labels: Vec::new(),
        })
        .unwrap();
        call(&s, "model_error", json!({"ms": 10, "error": "refused"}));
        s.append(&Item::Compaction {
            summary: "s".into(),
        })
        .unwrap();
        s.append(&Item::user("two")).unwrap();
        call(&s, "model_response", usage);
        s.append(&say("done")).unwrap();

        let history = crate::session::history::read(&s.path).unwrap();
        let events = crate::events::tail(&s.path, 100);
        let from = history.shown_from();
        let mut log = Log::default();
        log.resume(&s.path, from, saved(&history.parts[from..], &events, None));
        let shown = |log: &Log| {
            render(&log.entries, 100, false)
                .iter()
                .map(|r| strip_ansi(r))
                .filter(|r| !r.is_empty())
                .collect::<Vec<_>>()
        };
        let rows = shown(&log);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!(rows[2], "  done");
        assert!(
            rows[3].ends_with(" · big · 1.2s · 1.5k in (1k cached) · 7 out · try 2"),
            "{rows:?}"
        );

        let mut v = Viewer::new(&log, 100, 10);
        assert!(strip_ansi(&v.frame()[0]).contains("loads earlier"));
        assert!(!v.wants_earlier());
        v.on_key(key(KeyCode::Up));
        assert!(v.wants_earlier() && !v.wants_earlier());
        assert_eq!(log.load_earlier(), Ok(true));
        v.loaded_earlier(&log, None);
        assert_eq!(
            strip_ansi(&v.frame()[1]),
            "(earlier conversation compacted)"
        );
        v.on_key(key(KeyCode::Home));
        assert!(!strip_ansi(&v.frame()[0]).contains("loads earlier"));
        let rows = shown(&log);
        assert_eq!(rows[0], "› one");
        assert_eq!(rows[1], "  looking");
        assert!(rows[2].contains("Model call failed, sent again: overloaded"));
        assert!(rows.iter().all(|r| !r.contains('\u{1b}')), "{rows:?}");
        assert!(rows[3].contains(" · big · "), "{rows:?}");
        assert_eq!(rows[4], "✓ bash ls  2.5s");
        assert!(rows[6].contains("failed after 0.0s: refused"), "{rows:?}");
        assert_eq!(log.load_earlier(), Ok(false));
    }

    #[test]
    fn compact_view_folds_output_and_wheel_scrolls() {
        let mut l = log();
        l.tool_start("bash", "seq 10");
        l.tool_end(
            &(1..=10)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            None,
            false,
            None,
        );
        l.tool_start("edit_file", "a.rs");
        l.tool_end(
            "Edited a.rs.",
            Some("--- a/a.rs\n+++ b/a.rs\n@@ -3,2 +3,2 @@\n ctx\n-old\n+new\n"),
            false,
            None,
        );
        let full: Vec<String> = render(&l.entries, 60, false)
            .iter()
            .map(|r| strip_ansi(r))
            .collect();
        assert!(full.iter().any(|r| r == "  │ 10"), "{full:?}");
        assert!(full.iter().any(|r| r == "  │ 4 - old"), "{full:?}");
        assert!(full.iter().any(|r| r == "  │ 4 + new"), "{full:?}");
        let compact: Vec<String> = render(&l.entries, 60, true)
            .iter()
            .map(|r| strip_ansi(r))
            .collect();
        assert!(
            compact.iter().any(|r| r == "  │ … 7 more lines"),
            "{compact:?}"
        );
        assert!(
            compact.iter().any(|r| r == "• Thought · Thinking about it"),
            "{compact:?}"
        );
        let mut v = Viewer::new(&l, 60, 10);
        v.on_key(key(KeyCode::Left));
        assert!(v.refresh(&l, 60, 10));
        assert!(strip_ansi(&v.frame()[0]).contains("compact"));
        let end = v.top;
        v.wheel(true);
        assert_eq!(v.top, end - 3);
        v.wheel(false);
        assert_eq!(v.top, end);
        v.on_key(key(KeyCode::Right));
        assert!(v.refresh(&l, 60, 10));
    }

    #[test]
    fn highlight_marks_matches() {
        let h = highlight("a Needle b", "needle", false);
        assert_eq!(strip_ansi(&h), "a Needle b");
        assert!(h.contains("\x1b[7m"));
    }
}
