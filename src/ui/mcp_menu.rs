//! `/mcp` menu: the configured MCP servers, those that need you first, and
//! for each one its state, tools and what can be done about it. Typing
//! filters, Enter or → opens a server or runs an action, ← or Esc goes back,
//! Ctrl+C closes. Approving shows what the server runs first; removing and
//! rejecting ask for `y`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::menu::{self, Badge, List, Row, View};
use super::theme::{GRAY, GREEN, RED, YELLOW};
use crate::mcp::Status;

/// The state of a project server nobody approved yet.
pub const WAITING: &str = "waiting for approval";

pub struct Entry {
    pub name: String,
    /// From the project's `.mcp.json` rather than the profile.
    pub project: bool,
    /// Streamable HTTP, so it can have a sign-in.
    pub remote: bool,
    pub signed_in: bool,
    /// A state that keeps it from starting ([`WAITING`], disabled, …).
    pub fixed: Option<String>,
    pub status: Option<Status>,
    /// What it runs or connects to, safe to print.
    pub runs: Vec<String>,
    /// Identifies the project entry `runs` was made from.
    pub hash: String,
    pub tools: Vec<String>,
}

impl Entry {
    fn state(&self) -> String {
        match (&self.fixed, &self.status) {
            (Some(why), _) => why.clone(),
            (None, Some(status)) => status.label(),
            (None, None) => "not connected".into(),
        }
    }

    fn color(&self) -> nu_ansi_term::Color {
        match (&self.fixed, &self.status) {
            (Some(why), _) if why == WAITING => YELLOW,
            (Some(_), _) => GRAY,
            (None, Some(Status::Ready)) => GREEN,
            (None, Some(Status::Failed(_))) => RED,
            (None, Some(Status::NeedsAuth(_) | Status::Retrying(_))) => YELLOW,
            _ => GRAY,
        }
    }

    /// Servers that need the user come first.
    fn rank(&self) -> u8 {
        match (&self.fixed, &self.status) {
            (None, Some(Status::NeedsAuth(_))) => 0,
            (None, Some(Status::Failed(_))) => 1,
            (Some(why), _) if why == WAITING => 2,
            (None, Some(Status::Retrying(_))) => 3,
            (None, _) => 4,
            _ => 5,
        }
    }

    /// What can be done, the likely next step first: label and command.
    fn actions(&self) -> Vec<(&'static str, String)> {
        let n = &self.name;
        let mut out = Vec::new();
        let waiting = self.fixed.as_deref() == Some(WAITING);
        if waiting {
            out.push(("Approve", format!("/mcp approve {n} {}", self.hash)));
        } else if self.fixed.is_none() {
            match &self.status {
                Some(Status::NeedsAuth(_)) => out.push(("Log in", format!("/mcp login {n}"))),
                Some(Status::Ready | Status::Idle | Status::Connecting) => {}
                _ => out.push(("Connect", format!("/mcp connect {n}"))),
            }
            if self.remote {
                if self.signed_in {
                    out.push(("Log out", format!("/mcp logout {n}")));
                } else if !matches!(self.status, Some(Status::NeedsAuth(_))) {
                    out.push(("Log in", format!("/mcp login {n}")));
                }
            }
            if matches!(self.status, Some(Status::Ready | Status::Idle)) {
                out.push(("Disconnect", format!("/mcp disconnect {n}")));
            }
            if self.project {
                out.push(("Reject", format!("/mcp reject {n}")));
            }
        }
        let file = if self.project { "project" } else { "global" };
        out.push(("Remove", format!("/mcp remove --{file} {n}")));
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Close,
    /// Run this command and keep the menu open (it refreshes afterwards).
    Run(String),
}

struct Confirm {
    label: &'static str,
    command: String,
}

pub struct McpMenu {
    entries: Vec<Entry>,
    list: List,
    /// The server whose screen is open, with that screen's list.
    open: Option<(String, List)>,
    confirm: Option<Confirm>,
    /// A result or problem shown above the hints, and whether it is an error.
    pub notice: Option<(String, bool)>,
}

/// A row of a server's screen.
enum Item<'a> {
    Do(&'static str, String),
    Tool(&'a str),
}

impl McpMenu {
    pub fn new(entries: Vec<Entry>) -> Self {
        let mut m = Self {
            entries: Vec::new(),
            list: List::default(),
            open: None,
            confirm: None,
            notice: None,
        };
        m.set_entries(entries);
        m.list.selected = 0;
        m
    }

    /// Replace the servers, keeping the selected and the open one.
    pub fn set_entries(&mut self, mut entries: Vec<Entry>) {
        let keep = self.selected().map(|e| (e.name.clone(), e.project));
        entries.sort_by(|a, b| (a.rank(), &a.name, a.project).cmp(&(b.rank(), &b.name, b.project)));
        self.entries = entries;
        if let Some(keep) = keep {
            self.list.selected = self
                .rows()
                .iter()
                .position(|e| (e.name.clone(), e.project) == keep)
                .unwrap_or(0);
        }
        if let Some((name, _)) = &self.open {
            if !self.entries.iter().any(|e| e.name == *name) {
                self.open = None;
                self.confirm = None;
            }
        }
    }

    /// Change entries in place, as servers connect or fail. The order stays,
    /// so nothing moves under the cursor.
    pub fn update(&mut self, update: impl FnMut(&mut Entry)) {
        self.entries.iter_mut().for_each(update);
    }

    fn rows(&self) -> Vec<&Entry> {
        let words = self.list.words();
        self.entries
            .iter()
            .filter(|e| menu::matches(&format!("{} {}", e.name, e.state()), &words))
            .collect()
    }

    fn selected(&self) -> Option<&Entry> {
        let rows = self.rows();
        rows.get(self.list.selected.min(rows.len().saturating_sub(1)))
            .copied()
    }

    fn items(&self) -> Vec<Item<'_>> {
        let Some((name, list)) = &self.open else {
            return Vec::new();
        };
        let Some(e) = self.entries.iter().find(|e| e.name == *name) else {
            return Vec::new();
        };
        let words = list.words();
        let actions = e
            .actions()
            .into_iter()
            .filter(|(label, command)| menu::matches(&format!("{label} {command}"), &words))
            .map(|(label, command)| Item::Do(label, command));
        let tools = e
            .tools
            .iter()
            .filter(|t| menu::matches(t, &words))
            .map(|t| Item::Tool(t));
        actions.chain(tools).collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && key.code == KeyCode::Char('c') {
            return Action::Close;
        }
        self.notice = None;
        if let Some(confirm) = self.confirm.take() {
            // Approving was preceded by what it allows; the others need `y`.
            let yes = match key.code {
                KeyCode::Enter => confirm.label == "Approve",
                KeyCode::Char('y' | 'Y') => true,
                _ => false,
            };
            return if yes {
                Action::Run(confirm.command)
            } else {
                Action::None
            };
        }
        if self.open.is_some() {
            return self.on_server_key(key);
        }
        match key.code {
            KeyCode::Esc => return Action::Close,
            KeyCode::Enter | KeyCode::Right => {
                if let Some(name) = self.selected().map(|e| e.name.clone()) {
                    self.open = Some((name, List::default()));
                }
            }
            _ => {
                let count = self.rows().len();
                self.list.on_key(key, count, 0);
            }
        }
        Action::None
    }

    fn on_server_key(&mut self, key: KeyEvent) -> Action {
        let items = self.items();
        let count = items.len();
        let at = self.open.as_ref().map_or(0, |(_, l)| l.selected);
        match key.code {
            KeyCode::Esc | KeyCode::Left => self.open = None,
            KeyCode::Enter | KeyCode::Right => {
                let Some(Item::Do(label, command)) = items.into_iter().nth(at) else {
                    return Action::None;
                };
                if matches!(label, "Approve" | "Reject" | "Remove") {
                    self.confirm = Some(Confirm { label, command });
                } else {
                    return Action::Run(command);
                }
            }
            _ => {
                drop(items);
                if let Some((_, list)) = &mut self.open {
                    list.on_key(key, count, 0);
                }
            }
        }
        Action::None
    }

    /// The menu drawn in `width` columns and about `height` rows.
    pub fn render(&self, width: usize, height: usize) -> Vec<String> {
        let note = match (&self.confirm, &self.notice) {
            (Some(c), _) if c.label == "Approve" => {
                Some(("Enter approves exactly this; Esc cancels.".into(), YELLOW))
            }
            (Some(c), _) => Some((
                format!("{}? y confirms, any other key cancels.", c.label),
                YELLOW,
            )),
            (None, Some((n, error))) => Some((n.clone(), if *error { RED } else { GREEN })),
            _ => None,
        };
        let opened = self
            .open
            .as_ref()
            .and_then(|(name, list)| Some((self.entries.iter().find(|e| e.name == *name)?, list)));
        if let Some((e, list)) = opened {
            return self.render_server(e, list, note, width, height);
        }
        let rows = self.rows();
        let preview = self
            .selected()
            .map(|e| vec![e.state(), e.runs.first().cloned().unwrap_or_default()])
            .unwrap_or_default();
        let view = View {
            title: "MCP servers",
            tabs: Vec::new(),
            group: None,
            total: rows.len(),
            filter: &self.list.filter,
            rows: rows
                .iter()
                .map(|e| Row {
                    label: e.name.clone(),
                    detail: match e.tools.len() {
                        0 => String::new(),
                        1 => "1 tool".into(),
                        n => format!("{n} tools"),
                    },
                    badges: [
                        Some(Badge::new(
                            super::render::one_line(&e.state(), 40),
                            e.color(),
                        )),
                        e.project.then(|| Badge::new("project", GRAY)),
                    ]
                    .into_iter()
                    .flatten()
                    .collect(),
                    dim: e.rank() == 5,
                })
                .collect(),
            selected: self.list.selected,
            empty: vec![
                "No MCP servers. Add one: /mcp add NAME URL, or /mcp add NAME -- COMMAND".into(),
            ],
            preview,
            note,
            input: None,
            hints: vec![("Enter", "Open"), ("Esc", "Close")],
        };
        menu::render(&view, width, height)
    }

    fn render_server(
        &self,
        e: &Entry,
        list: &List,
        note: Option<(String, nu_ansi_term::Color)>,
        width: usize,
        height: usize,
    ) -> Vec<String> {
        let approving = self.confirm.as_ref().is_some_and(|c| c.label == "Approve");
        let mut preview = vec![e.state()];
        preview.extend(e.runs.iter().map(|l| l.trim().to_string()));
        let rows: Vec<Row> = self
            .items()
            .into_iter()
            .map(|item| match item {
                Item::Do(label, command) => Row {
                    label: label.into(),
                    detail: command,
                    badges: Vec::new(),
                    dim: false,
                },
                Item::Tool(name) => Row {
                    label: name.into(),
                    detail: String::new(),
                    badges: Vec::new(),
                    dim: false,
                },
            })
            .collect();
        let view = View {
            title: &e.name,
            tabs: Vec::new(),
            group: None,
            total: rows.len(),
            filter: &list.filter,
            rows,
            selected: list.selected,
            empty: vec!["Nothing matches.".into()],
            preview: if approving {
                Vec::new()
            } else {
                preview.clone()
            },
            note,
            input: None,
            hints: match &self.confirm {
                Some(_) if approving => vec![("Enter", "Approve"), ("Esc", "Cancel")],
                Some(_) => vec![("y", "Yes"), ("any other key", "No")],
                None => vec![("Enter", "Run"), ("←", "Back"), ("^C", "Close")],
            },
        };
        let mut out = menu::render(&view, width, height);
        if approving {
            // All of it, wrapped rather than cut: this is what gets trusted.
            let what: Vec<String> = e
                .runs
                .iter()
                .flat_map(|l| menu::wrap_text(l, width.max(20), usize::MAX))
                .collect();
            let at = out.len().min(2);
            out.splice(at..at, what);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::render::{strip_ansi, visible_width};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn entry(name: &str, status: Option<Status>) -> Entry {
        Entry {
            name: name.into(),
            project: false,
            remote: true,
            signed_in: false,
            fixed: None,
            status,
            runs: vec![format!("  http: https://{name}.test/mcp")],
            hash: "h1".into(),
            tools: Vec::new(),
        }
    }

    fn text(m: &McpMenu) -> String {
        let rows = m.render(80, 40);
        assert!(rows.iter().all(|r| visible_width(r) <= 80));
        strip_ansi(&rows.join("\n"))
    }

    #[test]
    fn servers_that_need_you_come_first_and_two_enters_log_in() {
        let mut ready = entry("alpha", Some(Status::Ready));
        ready.tools = vec!["mcp__alpha__a".into(), "mcp__alpha__b".into()];
        let mut m = McpMenu::new(vec![
            ready,
            entry("zeta", Some(Status::NeedsAuth(None))),
            entry("beta", Some(Status::Failed("no answer".into()))),
        ]);
        let names: Vec<&str> = m.rows().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["zeta", "beta", "alpha"]);
        assert!(text(&m).contains("2 tools"));
        assert_eq!(m.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(
            m.on_key(key(KeyCode::Enter)),
            Action::Run("/mcp login zeta".into())
        );
        m.on_key(key(KeyCode::Left));
        for c in "alp".chars() {
            m.on_key(key(KeyCode::Char(c)));
        }
        m.on_key(key(KeyCode::Right));
        for c in "__b".chars() {
            m.on_key(key(KeyCode::Char(c)));
        }
        let shown = text(&m);
        assert!(shown.contains("mcp__alpha__b") && !shown.contains("mcp__alpha__a"));
        assert_eq!(m.on_key(key(KeyCode::Enter)), Action::None, "a tool");
        assert_eq!(m.on_key(key(KeyCode::Esc)), Action::None);
        assert_eq!(m.on_key(key(KeyCode::Esc)), Action::Close);
    }

    #[test]
    fn approving_shows_all_of_the_command_and_removing_asks() {
        let long = "x".repeat(200);
        let mut e = entry("proj", None);
        e.project = true;
        e.fixed = Some(WAITING.into());
        e.runs = vec![format!("  runs: npx {long} --last-flag")];
        let mut m = McpMenu::new(vec![e]);
        m.on_key(key(KeyCode::Enter));
        assert_eq!(m.on_key(key(KeyCode::Enter)), Action::None);
        assert!(text(&m).contains("--last-flag"));
        assert_eq!(
            m.on_key(key(KeyCode::Enter)),
            Action::Run("/mcp approve proj h1".into())
        );
        m.on_key(key(KeyCode::Down));
        m.on_key(key(KeyCode::Enter));
        assert_eq!(m.on_key(key(KeyCode::Enter)), Action::None, "needs y");
        m.on_key(key(KeyCode::Enter));
        assert_eq!(
            m.on_key(key(KeyCode::Char('y'))),
            Action::Run("/mcp remove --project proj".into())
        );
        // A server that went away closes its screen.
        m.set_entries(Vec::new());
        assert!(text(&m).contains("No MCP servers"));
    }
}
