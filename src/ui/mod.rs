//! Terminal frontends: the interactive pi-style TUI (`tui`) and a plain
//! renderer for `--print` and piped input.

mod admit;
mod chrome;
pub mod clipboard;
pub mod editor;
pub mod effort_menu;
mod files;
pub mod help_menu;
mod highlight;
pub mod history;
pub mod instances;
pub mod keys;
pub mod mcp_menu;
pub mod menu;
pub mod mode_menu;
mod model_steps;
pub mod picker;
mod render;
pub mod settings;
pub mod skills_menu;
pub mod statusline;
pub mod theme;
pub mod theme_menu;
pub mod tools_menu;
pub mod transcript;
pub mod tui;
mod usage_menu;

use std::path::Path;

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use nu_ansi_term::Style;
use serde_json::Value;

use crate::agent::{Approval, ApprovalRequest, Approver, Call, Ui};
use crate::ask_output::RunRecord;
use crate::tools::ToolOutput;
use crate::types::{Item, StreamEvent};
pub(crate) use render::one_line;
pub(crate) use render::sanitize_text;
pub(crate) use render::wrap_styled;
use render::{dim, paint};

/// Whether an interactive menu can open: the TUI runs and stdin and stdout
/// are terminals. Every menu entry point asks this; elsewhere (piped input,
/// `-p`, editors over ACP, CI) commands print text instead.
pub fn menus_available() -> bool {
    tui::active().is_some() && io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// When no menu can open: print `hint` (the subcommands that do the same)
/// and return false.
pub fn menu_or_hint(hint: &str) -> bool {
    let ok = menus_available();
    if !ok {
        info(hint);
    }
    ok
}

/// Whether plain output may be colored at all: not with `--no-color` (which
/// is `theme::disable_colors`), `NO_COLOR` or on a dumb terminal.
fn colors() -> bool {
    std::env::var_os("NO_COLOR").is_none() && !theme::colors_disabled() && !dumb_terminal()
}

fn dumb_terminal() -> bool {
    std::env::var("TERM").as_deref() == Ok("dumb")
}

fn color_err() -> bool {
    colors() && io::stderr().is_terminal()
}

/// Non-interactive renderer: assistant text to stdout, tool activity to
/// stderr, approvals granted only when `yolo` (or asked on the terminal with
/// `prompt`).
pub struct PlainUi {
    pub yolo: bool,
    pub at_line_start: bool,
    /// Keep assistant text off stdout.
    pub quiet: bool,
    /// Ask y/N on stderr when stdin is a terminal instead of denying.
    pub prompt: bool,
    /// Collects the run for `--json` and `--stream-events`.
    pub record: Option<RunRecord>,
    /// A person reads the answer on a terminal: style it.
    pub styled: Option<Styled>,
}

/// The answer as it is styled for a terminal, a line at a time.
#[derive(Default)]
pub struct Styled {
    markdown: render::Markdown,
    /// The line still arriving.
    line: String,
}

impl Styled {
    /// The finished lines once `text` was added.
    fn push(&mut self, text: &str) -> String {
        self.line.push_str(text);
        let Some(end) = self.line.rfind('\n') else {
            return String::new();
        };
        let done: String = self.line.drain(..=end).collect();
        done.lines()
            .map(|l| self.markdown.line(l, colors()) + "\n")
            .collect()
    }

    /// What is left at the end of a message.
    fn finish(&mut self) -> String {
        let left = std::mem::take(&mut self.line);
        let shown = if left.is_empty() {
            left
        } else {
            self.markdown.line(&left, colors()) + "\n"
        };
        self.markdown = render::Markdown::default();
        shown
    }
}

/// Whether `• Working` stands on the last line of the terminal.
static ACTIVITY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn show_activity(label: &str) {
    if dumb_terminal() {
        return;
    }
    clear_activity();
    eprint!("{}", paint(color_err(), dim(), &format!("• {label}")));
    let _ = io::stderr().flush();
    ACTIVITY.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Remove the activity line before anything else is printed.
pub fn clear_activity() {
    if ACTIVITY.swap(false, std::sync::atomic::Ordering::Relaxed) {
        eprint!("\r\x1b[2K");
        let _ = io::stderr().flush();
    }
}

impl PlainUi {
    pub fn new(yolo: bool) -> Self {
        Self {
            yolo,
            at_line_start: true,
            quiet: false,
            prompt: false,
            record: None,
            styled: None,
        }
    }

    /// Say what the run waits for, where a person is watching.
    pub fn activity(&self, label: &str) {
        if self.styled.is_some() {
            show_activity(label);
        }
    }

    fn write(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        clear_activity();
        let mut out = io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        self.at_line_start = text.ends_with('\n');
    }
}

/// Drop terminal input that was already queued before an approval question is
/// drawn. Raw mode is enabled only for the drain so canonical type-ahead that
/// is already readable can be discarded instead of answering the prompt.
fn drain_terminal_typeahead() {
    if !io::stdin().is_terminal() {
        return;
    }
    let raw = crossterm::terminal::enable_raw_mode().is_ok();
    while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
        if crossterm::event::read().is_err() {
            break;
        }
    }
    if raw {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Put a permission question to the person at the terminal (stderr/stdin).
fn parse_terminal_answer(input: &str, save: bool, trust_session: bool) -> Result<Approval, String> {
    let answer = input.trim();
    if answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes") {
        return Ok(Approval::Yes);
    }
    if save && (answer.eq_ignore_ascii_case("s") || answer.eq_ignore_ascii_case("save")) {
        return Ok(Approval::AlwaysSave);
    }
    if trust_session {
        if answer.eq_ignore_ascii_case("trust session") {
            return Ok(Approval::Always);
        }
        if answer.eq_ignore_ascii_case("a")
            || answer.eq_ignore_ascii_case("always")
            || answer.eq_ignore_ascii_case("t")
            || answer.eq_ignore_ascii_case("trust")
        {
            return Err("session trust is broad; type `trust session` to choose it explicitly, or choose a narrower answer".into());
        }
    } else if answer.eq_ignore_ascii_case("a") || answer.eq_ignore_ascii_case("always") {
        return Ok(Approval::Always);
    }
    Ok(Approval::No)
}

/// Put a permission question to the person at the terminal (stderr/stdin).
async fn ask_terminal(question: String, save: bool, trust_session: bool) -> Approval {
    tokio::task::spawn_blocking(move || {
        clear_activity();
        drain_terminal_typeahead();
        let options = match (save, trust_session) {
            (true, true) => "[y/N/s(save exact action)/type `trust session`]",
            (true, false) => "[y/N/s(save)/a(lways)]",
            (false, true) => "[y/N/type `trust session`]",
            (false, false) => "[y/N/a(lways)]",
        };
        loop {
            eprint!("{question} {options} ");
            let _ = io::stderr().flush();
            let mut line = String::new();
            if io::stdin().read_line(&mut line).is_err() {
                return Approval::No;
            }
            match parse_terminal_answer(&line, save, trust_session) {
                Ok(approval) => return approval,
                Err(message) => eprintln!("{message}"),
            }
        }
    })
    .await
    .unwrap_or(Approval::No)
}

#[cfg(test)]
mod terminal_answer_tests {
    use super::*;

    #[test]
    fn boundary_session_trust_requires_the_full_phrase() {
        for input in [
            "trust session",
            "Trust Session",
            "  trust session  
",
        ] {
            assert_eq!(
                parse_terminal_answer(input, true, true).unwrap(),
                Approval::Always
            );
        }
        for input in ["a", "always", "t", "trust"] {
            let err = parse_terminal_answer(input, true, true).unwrap_err();
            assert!(err.contains("trust session"), "{err}");
        }
        assert_eq!(
            parse_terminal_answer("y", true, true).unwrap(),
            Approval::Yes
        );
        assert_eq!(
            parse_terminal_answer("s", true, true).unwrap(),
            Approval::AlwaysSave
        );
    }

    #[test]
    fn non_boundary_always_answer_is_unchanged() {
        assert_eq!(
            parse_terminal_answer("a", false, false).unwrap(),
            Approval::Always
        );
        assert_eq!(
            parse_terminal_answer("always", true, false).unwrap(),
            Approval::Always
        );
        assert_eq!(
            parse_terminal_answer("trust", true, false).unwrap(),
            Approval::No
        );
    }
}

fn can_prompt(prompt: bool) -> bool {
    prompt && io::stdin().is_terminal()
}

#[async_trait::async_trait]
impl Ui for PlainUi {
    fn notice(&mut self, msg: &str) {
        if let Some(r) = &mut self.record {
            r.notices.push(msg.to_string());
        }
        clear_activity();
        eprintln!("{}", sanitize_text(msg));
    }
    fn stream(&mut self, event: &StreamEvent) {
        if let Some(r) = &mut self.record {
            r.stream(event);
        }
        match event {
            StreamEvent::Retrying(status) => {
                clear_activity();
                eprintln!("{}", sanitize_text(status));
            }
            StreamEvent::Reasoning(_) if self.at_line_start => self.activity("Thinking"),
            StreamEvent::Text(t) if !self.quiet => {
                let mut text = sanitize_text(t);
                if let Some(styled) = &mut self.styled {
                    text = styled.push(&text);
                }
                self.write(&text);
            }
            _ => {}
        }
    }
    fn end_message(&mut self) {
        if let Some(r) = &mut self.record {
            r.end_message();
        }
        if let Some(rest) = self.styled.as_mut().map(Styled::finish) {
            self.write(&rest);
        }
        if !std::mem::replace(&mut self.at_line_start, true) {
            println!();
        }
        clear_activity();
    }
    /// No line break: the next reply goes on from here.
    fn end_cut_message(&mut self) {
        if let Some(r) = &mut self.record {
            r.end_cut_message();
        }
    }
    fn tool_start(&mut self, tool: &str, summary: &str) {
        clear_activity();
        eprintln!("● {tool}  {}", one_line(summary, 120));
        self.activity("Working");
    }
    fn tool_end(&mut self, tool: &str, output: &ToolOutput) {
        if output.is_error {
            clear_activity();
            eprintln!("  {tool} failed: {}", one_line(&output.content, 160));
        }
        self.activity("Working");
    }
    fn call_started(&mut self, call: &Call<'_>) {
        if let Some(r) = &mut self.record {
            r.call_started(call);
        }
    }
    fn call_ended(&mut self, call: &Call<'_>, output: &ToolOutput) {
        if let Some(r) = &mut self.record {
            r.call_ended(call, output);
        }
    }
    async fn approve(&mut self, req: &ApprovalRequest<'_>) -> Approval {
        if self.yolo && !req.needs_person {
            return Approval::Yes;
        }
        if can_prompt(self.prompt) {
            let question = format!("Allow {}  {}?", req.tool, approval_line(req.summary, 120));
            return ask_terminal(question, req.save_rule.is_some(), req.trust_session).await;
        }
        clear_activity();
        eprintln!(
            "● {}  {} — denied ({})",
            req.tool,
            approval_line(req.summary, 120),
            denied_hint(req)
        );
        Approval::No
    }
    fn approver(&self) -> Option<std::sync::Arc<dyn Approver>> {
        Some(std::sync::Arc::new(PlainApprover {
            yolo: self.yolo,
            prompt: self.prompt,
        }))
    }
}

/// Print mode usually has nobody to ask: allow with --yolo, ask on the
/// terminal with --prompt-permissions, otherwise deny and say so.
struct PlainApprover {
    yolo: bool,
    prompt: bool,
}

#[async_trait::async_trait]
impl Approver for PlainApprover {
    async fn approve(&self, origin: &str, req: &ApprovalRequest<'_>) -> Approval {
        if self.yolo && !req.needs_person {
            return Approval::Yes;
        }
        if can_prompt(self.prompt) {
            let question = format!(
                "Allow {} · {}  {}?",
                approval_line(origin, 60),
                req.tool,
                approval_line(req.summary, 120)
            );
            return ask_terminal(question, req.save_rule.is_some(), req.trust_session).await;
        }
        clear_activity();
        eprintln!(
            "● {} · {}  {} — denied ({})",
            approval_line(origin, 60),
            req.tool,
            approval_line(req.summary, 120),
            denied_hint(req)
        );
        Approval::No
    }
}

/// One approval-prompt line whose control bytes remain visible.
fn approval_line(text: &str, max: usize) -> String {
    let escaped = crate::textsafe::escape_controls(text).replace('\n', "\\n");
    one_line(&escaped, max)
}

/// Why print mode denied a call it could not ask about.
fn denied_hint(req: &ApprovalRequest<'_>) -> &'static str {
    if req.needs_person {
        "it follows untrusted content and needs a person's approval: use --prompt-permissions"
    } else {
        "use --yolo to allow"
    }
}

/// A short human digest of raw JSON tool arguments.
fn args_digest(args: &str) -> String {
    let scalar = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    let text = match serde_json::from_str::<Value>(args) {
        Ok(Value::Object(m)) => ["command", "path", "file_path", "pattern", "url", "query"]
            .iter()
            .find_map(|k| m.get(*k).and_then(scalar))
            .or_else(|| m.values().find_map(scalar))
            .unwrap_or_default(),
        _ => args.to_string(),
    };
    one_line(&text, 80)
}

/// Show a resumed transcript: user messages, answers and tool calls.
/// The transcript viewer has the same turns with full output and how each
/// model call went, and loads earlier ones from the session at `path`.
pub fn replay(path: Option<&Path>, items: &[Item]) {
    let Some(screen) = tui::active() else { return };
    let saved = path.and_then(|p| Some((p, crate::session::history::read(p).ok()?)));
    let mut s = screen.lock().unwrap_or_else(|e| e.into_inner());
    s.log.clear();
    let Some((path, history)) = saved else {
        return print_items(&mut s, items.iter());
    };
    let from = history.shown_from();
    let shown = &history.parts[from..];
    print_items(&mut s, shown.iter().flatten().map(|i| &i.item));
    let events = crate::events::tail(path, usize::MAX);
    s.log
        .resume(path, from, transcript::saved(shown, &events, None));
}

fn print_items<'a>(s: &mut tui::Screen, items: impl Iterator<Item = &'a Item>) {
    for item in items {
        match item {
            Item::User { text, .. } => s.print_user(text),
            Item::Assistant { text } => s.print_markdown(text),
            Item::ToolCall {
                name, arguments, ..
            } => s.print_tool(name, &args_digest(arguments), None),
            Item::ToolResult {
                output, is_error, ..
            } => s.log.tool_end(output, None, *is_error, None),
            Item::Compaction { .. } => s.print_info("  (earlier conversation compacted)", dim()),
            _ => {}
        }
    }
}

/// How a model call of the main agent went, for the transcript viewer.
pub fn model_call(kind: &str, record: &Value) {
    if let Some(entry) = transcript::call_entry(kind, record, chrono::Local::now()) {
        if let Some(screen) = tui::active() {
            let mut s = screen.lock().unwrap_or_else(|e| e.into_inner());
            s.log.push(entry);
        }
    }
}

/// The startup banner. Only the interactive UI shows one: print mode and
/// piped output stay quiet.
pub fn banner(version: &str) {
    if let Some(screen) = tui::active() {
        screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .print_banner(version);
    }
}

/// A listing whose rows are cut to the terminal width.
pub fn list(lines: &[String]) {
    match tui::active() {
        Some(screen) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .print_list(lines),
        None => lines.iter().for_each(|l| eprintln!("{}", sanitize_text(l))),
    }
}

/// A complete CLI report (`nyq status`, `nyq doctor`, ...): stdout when no
/// TUI owns the screen, so it can be piped like the command's JSON form.
pub fn report(lines: &[String]) {
    match tui::active() {
        Some(screen) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .print_list(lines),
        None => lines.iter().for_each(|l| println!("{}", sanitize_text(l))),
    }
}

/// The first line of `text`, cut to `width` columns.
pub(crate) fn clip_line(text: &str, width: usize) -> String {
    render::one_line(text.lines().next().unwrap_or(""), width)
}

/// The session title shown in the status line and the window title.
pub fn set_session_title(title: &str) {
    if let Some(screen) = tui::active() {
        let mut s = screen.lock().unwrap_or_else(|e| e.into_inner());
        s.footer.title = one_line(title, 200);
        s.redraw();
    }
}

pub fn info(msg: &str) {
    let msg = sanitize_text(msg);
    match tui::active() {
        Some(screen) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .print_info(&msg, Style::new()),
        None => {
            clear_activity();
            eprintln!("{msg}")
        }
    }
}

/// Info whose second line is nyq's own http(s) URL. In the TUI it is an
/// OSC-8 hyperlink that survives soft wrapping; outside it stays plain text.
pub fn info_link(intro: &str, url: &str) {
    let intro = sanitize_text(intro);
    let safe = reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
        && !url.chars().any(char::is_control);
    match tui::active() {
        Some(screen) => {
            let url = if safe {
                render::link(url, url)
            } else {
                sanitize_text(url)
            };
            screen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .print_trusted_info(&format!("{intro}\n  {url}"), Style::new());
        }
        None => eprintln!("{intro}\n  {}", sanitize_text(url)),
    }
}

/// What resuming had to repair (see `session::Recovery`), one notice per finding.
pub fn recovery(recovery: &crate::session::Recovery) {
    for note in recovery.notes() {
        info(&format!("Recovered: {note}"));
    }
}

pub fn error(msg: &str) {
    let msg = sanitize_text(msg);
    let style = theme::fg(theme::RED);
    match tui::active() {
        Some(screen) => screen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .print_error(&msg),
        None => {
            clear_activity();
            eprintln!("{}", paint(color_err(), style, &format!("error: {msg}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc8_links_are_preserved_across_soft_wraps() {
        let url = "https://app.zalthar.com/cli/authorize?state=abc&code_challenge=xyz";
        let linked = render::link(url, url);
        let rows = render::wrap_row(&format!("  {linked}"), 32);
        assert!(rows.len() > 1, "{rows:?}");
        assert!(rows.iter().all(|r| r.contains("\x1b]8;;")), "{rows:?}");
        assert_eq!(
            render::strip_ansi(&rows.join("")).replace(' ', ""),
            format!("  {url}").replace(' ', "")
        );
    }

    #[test]
    fn no_menus_without_the_tui_and_a_terminal() {
        // Tests run without the TUI (and usually without a terminal).
        assert!(!menus_available());
        assert!(!menu_or_hint("  use /skills list"));
    }

    #[test]
    fn print_approvals_refuse_the_non_terminal_test_stdin() {
        assert!(!can_prompt(true));
        drain_terminal_typeahead();
    }

    #[tokio::test]
    async fn print_yolo_never_auto_approves_a_mandatory_person_request() {
        let req = ApprovalRequest {
            tool: "bash",
            summary: "touch x",
            preview: None,
            rule: None,
            save_rule: None,
            needs_person: true,
            trust_session: false,
        };
        let mut ui = PlainUi::new(true);
        assert_eq!(ui.approve(&req).await, Approval::No);
        let approver = PlainApprover {
            yolo: true,
            prompt: false,
        };
        assert_eq!(approver.approve("subagent", &req).await, Approval::No);

        let ordinary = ApprovalRequest {
            needs_person: false,
            ..req
        };
        assert_eq!(ui.approve(&ordinary).await, Approval::Yes);
        assert_eq!(approver.approve("subagent", &ordinary).await, Approval::Yes);
    }

    #[test]
    fn styled_answers_come_a_line_at_a_time() {
        let mut styled = Styled::default();
        assert_eq!(styled.push("one"), "");
        let shown = styled.push(" two\nthr");
        assert!(shown.contains("one two") && shown.ends_with('\n'));
        assert!(styled.finish().contains("thr"));
        assert_eq!(styled.finish(), "");
    }

    #[test]
    fn approval_lines_keep_control_bytes_visible() {
        assert_eq!(
            approval_line("echo hi\u{1b}]rm -rf x", 120),
            "echo hi\\x1b]rm -rf x"
        );
        assert_eq!(
            approval_line("echo hi\n\u{1b}]rm -rf x", 120),
            "echo hi\\n\\x1b]rm -rf x"
        );
        assert_eq!(approval_line("a\tb", 120), "a\\x09b");
        assert_eq!(approval_line("safe\u{202e}txt", 120), "safe<U+202E>txt");
    }

    #[test]
    fn digest_prefers_meaningful_keys() {
        assert_eq!(
            args_digest(r#"{"timeout":5,"command":"cargo test"}"#),
            "cargo test"
        );
        assert_eq!(args_digest(r#"{"x":{"y":1},"name":"hi"}"#), "hi");
        assert_eq!(args_digest("not json"), "not json");
    }
}
