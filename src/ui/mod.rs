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

use crate::agent::{Approval, ApprovalRequest, Approver, Ui};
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

fn color_err() -> bool {
    std::env::var_os("NO_COLOR").is_none() && io::stderr().is_terminal()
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
    /// Collects the run for `--json`.
    pub record: Option<RunRecord>,
}

/// What `ask --json` reports about a run.
#[derive(Default, Debug)]
pub struct RunRecord {
    /// All assistant text.
    pub output: String,
    /// Assistant text after the last tool call: the final answer.
    pub final_output: String,
    pub tool_calls: Vec<Value>,
    /// Notices from the loop (e.g. reaching the step limit).
    pub notices: Vec<String>,
}

impl RunRecord {
    fn tool_start(&mut self, tool: &str, summary: &str) {
        self.final_output.clear();
        self.tool_calls
            .push(serde_json::json!({"name": tool, "summary": summary, "status": "running"}));
    }

    fn tool_end(&mut self, tool: &str, output: &ToolOutput) {
        let status = match (
            output.is_error,
            output.content.starts_with("The user denied"),
        ) {
            (false, _) => "ok",
            (true, true) => "denied",
            (true, false) => "error",
        };
        let running = self
            .tool_calls
            .iter()
            .rposition(|c| c["name"] == tool && c["status"] == "running");
        let index = running.unwrap_or_else(|| {
            self.tool_calls.push(serde_json::json!({"name": tool}));
            self.tool_calls.len() - 1
        });
        let entry = &mut self.tool_calls[index];
        entry["status"] = status.into();
        entry["output"] = clip(&output.content, 4000).into();
    }
}

/// At most `max` bytes of `s`, cut on a character boundary.
fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

impl PlainUi {
    pub fn new(yolo: bool) -> Self {
        Self {
            yolo,
            at_line_start: true,
            quiet: false,
            prompt: false,
            record: None,
        }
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
        eprintln!("{}", sanitize_text(msg));
    }
    fn stream(&mut self, event: &StreamEvent) {
        if let StreamEvent::Retrying(status) = event {
            eprintln!("{}", sanitize_text(status));
        }
        if let StreamEvent::Text(t) = event {
            if let Some(r) = &mut self.record {
                r.output.push_str(t);
                r.final_output.push_str(t);
            }
            let t = sanitize_text(t);
            if !t.is_empty() && !self.quiet {
                let mut out = io::stdout().lock();
                let _ = out.write_all(t.as_bytes());
                let _ = out.flush();
                self.at_line_start = t.ends_with('\n');
            }
        }
    }
    fn end_message(&mut self) {
        if let Some(r) = &mut self.record {
            if !r.output.is_empty() && !r.output.ends_with('\n') {
                r.output.push('\n');
            }
        }
        if !std::mem::replace(&mut self.at_line_start, true) {
            println!();
        }
    }
    /// No line break: the next reply goes on from here.
    fn end_cut_message(&mut self) {}
    fn tool_start(&mut self, tool: &str, summary: &str) {
        if let Some(r) = &mut self.record {
            r.tool_start(tool, summary);
        }
        eprintln!("● {tool}  {}", one_line(summary, 120));
    }
    fn tool_end(&mut self, tool: &str, output: &ToolOutput) {
        if let Some(r) = &mut self.record {
            r.tool_end(tool, output);
        }
        if output.is_error {
            eprintln!("  {tool} failed: {}", one_line(&output.content, 160));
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
        None => eprintln!("{msg}"),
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
        None => eprintln!("{}", paint(color_err(), style, &format!("error: {msg}"))),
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
    fn run_record_tracks_the_final_answer_and_tool_results() {
        let mut ui = PlainUi::new(false);
        ui.quiet = true;
        ui.record = Some(RunRecord::default());
        ui.stream(&StreamEvent::Text("Looking.".into()));
        ui.end_message();
        ui.tool_start("bash", "ls");
        ui.tool_end("bash", &ToolOutput::ok("a\nb"));
        // A denied call never started.
        ui.tool_end(
            "write_file",
            &ToolOutput::err("The user denied this tool call."),
        );
        ui.stream(&StreamEvent::Text("Two files.".into()));
        ui.end_message();
        let r = ui.record.unwrap();
        assert_eq!(r.output, "Looking.\nTwo files.\n");
        assert_eq!(r.final_output, "Two files.");
        assert_eq!(r.tool_calls[0]["status"], "ok");
        assert_eq!(r.tool_calls[0]["summary"], "ls");
        assert_eq!(r.tool_calls[1]["status"], "denied");
        assert_eq!(clip("ééé", 3), "é…");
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
