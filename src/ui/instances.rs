//! The conversations open in this process, and which of them is on screen.
//!
//! Each has its own [`Screen`]: input, transcript, queue, approval, question.
//! Only the one on screen draws and gets keys; the others keep their state
//! and what they printed until they are shown. Lock order: a screen may take
//! the roster's lock, never the other way round, and nobody holds two screens.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::tui::{lock, Command, Screen, Tui};
use crate::instance::Id;

/// Conversations open at once; the list's number keys reach all of them.
pub const MAX: usize = 9;

/// Windows whose conversations are remembered.
const GROUPS_KEPT: usize = 100;

type Launcher = Arc<dyn Fn(Tui, Option<String>) + Send + Sync>;

/// What a conversation is doing, as the list shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    /// The last turn ended while the conversation was off screen: done,
    /// with an error, or interrupted.
    Finished,
    Failed,
    Stopped,
    Working,
    Approval,
    Question,
    Closing,
}

impl State {
    /// Stopped until the user answers.
    pub fn waits(self) -> bool {
        matches!(self, State::Approval | State::Question)
    }
}

#[derive(Clone)]
pub struct Row {
    pub id: Id,
    pub title: String,
    /// The model and its effort.
    pub model: String,
    pub state: State,
    /// When it entered this state.
    pub since: Instant,
}

impl Row {
    pub fn status(&self) -> String {
        match self.state {
            State::Idle => "idle".into(),
            State::Finished => "finished".into(),
            State::Failed => "failed".into(),
            State::Stopped => "stopped".into(),
            State::Working => format!(
                "working {}",
                super::chrome::clock(self.since.elapsed().as_secs())
            ),
            State::Approval => "waiting for approval".into(),
            State::Question => "waiting for your answer".into(),
            State::Closing => "closing".into(),
        }
    }
}

struct Entry {
    row: Row,
    screen: Arc<Mutex<Screen>>,
    commands: mpsc::UnboundedSender<Command>,
    /// Its saved session.
    session: Option<String>,
    /// It ended. Its screen stays, so that late output still has a place to
    /// go that is not the terminal.
    gone: bool,
}

pub struct Front {
    pub id: Id,
    pub screen: Arc<Mutex<Screen>>,
    pub commands: mpsc::UnboundedSender<Command>,
}

struct Roster {
    entries: Vec<Entry>,
    front: Option<Id>,
    /// The highest number given out.
    last: u32,
    /// Bumped on every change the screen shows.
    changed: u64,
    quitting: bool,
    launcher: Option<Launcher>,
    /// Where the groups are kept, once a conversation has a saved session.
    home: Option<PathBuf>,
    /// Saved sessions of the conversations that ended.
    saved: Vec<String>,
    /// Why the last one ended, when nobody was left to tell.
    failed: Option<String>,
    /// The upgrade to start once the terminal is free.
    relaunch: Option<crate::auto_upgrade::Relaunch>,
}

static ROSTER: Mutex<Roster> = Mutex::new(Roster {
    entries: Vec::new(),
    front: None,
    last: 1,
    changed: 0,
    quitting: false,
    launcher: None,
    home: None,
    saved: Vec::new(),
    failed: None,
    relaunch: None,
});

/// One switch at a time.
static SWITCH: Mutex<()> = Mutex::new(());

fn roster() -> MutexGuard<'static, Roster> {
    ROSTER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which saved sessions share a window: one list per window, latest last.
fn read_groups(home: &Path) -> Vec<Vec<String>> {
    std::fs::read(groups_path(home))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn groups_path(home: &Path) -> PathBuf {
    home.join("windows.json")
}

/// The other sessions of the window `session` was in, in order.
pub fn group_of(home: &Path, session: &str) -> Vec<String> {
    let mut groups = read_groups(home);
    let at = groups.iter().rposition(|g| g.iter().any(|s| s == session));
    let mut group = at.map(|i| groups.swap_remove(i)).unwrap_or_default();
    group.retain(|s| s != session);
    group
}

/// Remember that `ids` share a window. A session is in one group only.
fn save_group(home: &Path, ids: &[String]) {
    let before = read_groups(home);
    let mut groups = before.clone();
    groups.retain(|g| !g.iter().any(|s| ids.contains(s)));
    if ids.len() > 1 {
        groups.push(ids.to_vec());
    }
    let extra = groups.len().saturating_sub(GROUPS_KEPT);
    groups.drain(..extra);
    if groups == before {
        return;
    }
    // Only a convenience: without it, each session still resumes alone.
    if let Ok(bytes) = serde_json::to_vec(&groups) {
        let _ = crate::session::write_private(&groups_path(home), &bytes);
    }
}

/// The saved session of a conversation, None before its first message.
pub fn set_session(home: &Path, id: Id, session: Option<String>) {
    let mut r = roster();
    let Some(e) = r.entries.iter_mut().find(|e| e.row.id == id) else {
        return;
    };
    if e.session == session {
        return;
    }
    e.session = session;
    r.home = Some(home.to_path_buf());
    r.keep_group();
}

impl Roster {
    /// Save which sessions are open together. Not while quitting: then they
    /// end one by one, but belong together.
    fn keep_group(&self) {
        let Some(home) = self.home.as_ref().filter(|_| !self.quitting) else {
            return;
        };
        let ids: Vec<String> = self.open().filter_map(|e| e.session.clone()).collect();
        if !ids.is_empty() {
            save_group(home, &ids);
        }
    }

    fn find(&self, id: Id) -> Option<&Entry> {
        self.entries.iter().find(|e| e.row.id == id)
    }

    fn open(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| !e.gone)
    }

    /// Where to go when `id` closes: the one before it, else the one after.
    fn neighbour(&self, id: Id) -> Option<Id> {
        let able = |e: &&Entry| e.row.id != id && !e.gone && e.row.state != State::Closing;
        self.entries
            .iter()
            .filter(able)
            .rfind(|e| e.row.id < id)
            .or_else(|| self.entries.iter().find(able))
            .map(|e| e.row.id)
    }
}

/// Add a conversation; the first one goes on screen.
pub fn add(id: Id, screen: Arc<Mutex<Screen>>, commands: mpsc::UnboundedSender<Command>) {
    let mut r = roster();
    r.entries.push(Entry {
        row: Row {
            id,
            title: String::new(),
            model: String::new(),
            state: State::Idle,
            since: Instant::now(),
        },
        screen,
        commands,
        session: None,
        gone: false,
    });
    r.front.get_or_insert(id);
    r.last = r.last.max(id.0);
    r.changed += 1;
}

/// The terminal was given back: output goes to stderr again.
pub fn clear() {
    let mut r = roster();
    r.entries.clear();
    r.front = None;
    r.launcher = None;
    r.home = None;
}

/// The screen of the conversation this thread works for.
pub fn active() -> Option<Arc<Mutex<Screen>>> {
    let id = crate::instance::current();
    roster().find(id).map(|e| e.screen.clone())
}

/// The conversation on screen, which gets the keys.
pub fn front() -> Option<Front> {
    let r = roster();
    let e = r.find(r.front?)?;
    Some(Front {
        id: e.row.id,
        screen: e.screen.clone(),
        commands: e.commands.clone(),
    })
}

/// Every open conversation, oldest first.
pub fn rows() -> Vec<Row> {
    roster().open().map(|e| e.row.clone()).collect()
}

/// Changes whenever [`rows`] would show something else.
pub fn changed() -> u64 {
    roster().changed
}

/// A screen's title, model and state, as shown to the others.
pub fn publish(id: Id, title: &str, model: &str, state: State) {
    let mut r = roster();
    let Some(e) = r.entries.iter_mut().find(|e| e.row.id == id) else {
        return;
    };
    if e.row.title == title && e.row.model == model && e.row.state == state {
        return;
    }
    if e.row.state != state {
        e.row.since = Instant::now();
    }
    e.row.title = title.to_string();
    e.row.model = model.to_string();
    e.row.state = state;
    r.changed += 1;
}

/// Put `to` on screen. Call it without holding any screen.
pub fn switch(to: Id) {
    let _one = SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let (old, new) = {
        let r = roster();
        let Some(new) = r.find(to).filter(|e| !e.gone && !r.quitting) else {
            return;
        };
        if r.front == Some(to) {
            return;
        }
        let old = r.front.and_then(|id| r.find(id));
        (old.map(|e| e.screen.clone()), new.screen.clone())
    };
    // The old screen lets go of the terminal before the new one draws.
    if let Some(old) = old {
        lock(&old).hide();
    }
    {
        let mut r = roster();
        r.front = Some(to);
        r.changed += 1;
    }
    let size = crossterm::terminal::size().ok();
    lock(&new).show(size);
}

/// Every other screen learns the terminal's new size. Call it without
/// holding any screen.
pub fn resized(front: Id, width: u16, height: u16) {
    let others: Vec<_> = roster()
        .open()
        .filter(|e| e.row.id != front)
        .map(|e| e.screen.clone())
        .collect();
    for s in others {
        lock(&s).set_size(width, height);
    }
}

/// How `/launch` starts a conversation on the [`Tui`] it is given.
pub fn set_launcher(f: impl Fn(Tui, Option<String>) + Send + Sync + 'static) {
    roster().launcher = Some(Arc::new(f));
}

/// Start another conversation, or the saved one `resume`, off screen. It runs
/// on its own from here on.
pub fn launch(resume: Option<String>) -> Result<Id, String> {
    let (id, launcher) = {
        let mut r = roster();
        let Some(launcher) = r.launcher.clone().filter(|_| !r.quitting) else {
            return Err("another conversation cannot start now".into());
        };
        if r.open().count() >= MAX {
            return Err(format!(
                "{MAX} conversations are open, which is the most nyq holds; /close one first"
            ));
        }
        r.last += 1;
        (Id(r.last), launcher)
    };
    launcher(Tui::another(id), resume);
    Ok(id)
}

/// Stop `id` and leave its screen. Its turn is interrupted and an open
/// approval is refused; the others are not touched.
pub fn close(id: Id) {
    let Some((screen, commands)) = roster()
        .find(id)
        .map(|e| (e.screen.clone(), e.commands.clone()))
    else {
        return;
    };
    lock(&screen).shut();
    let _ = commands.send(Command::Close);
    step_off(id);
}

/// Move off `id` when it is on screen and another one can take over.
fn step_off(id: Id) {
    let next = {
        let r = roster();
        (r.front == Some(id)).then(|| r.neighbour(id)).flatten()
    };
    if let Some(next) = next {
        switch(next);
    }
}

/// `id` ended. `saved` is its session, when there is something to resume;
/// `failed` is why it could not go on.
pub fn leave(id: Id, saved: Option<String>, failed: Option<String>) {
    let quitting = {
        let mut r = roster();
        if let Some(e) = r.entries.iter_mut().find(|e| e.row.id == id) {
            e.gone = true;
        }
        // Closed on its own, it does not come back with the others.
        r.keep_group();
        let new = saved.iter().filter(|s| !r.saved.contains(s)).cloned();
        let new: Vec<String> = new.collect();
        r.saved.extend(new);
        r.changed += 1;
        r.quitting
    };
    if quitting {
        return;
    }
    step_off(id);
    let Some(front) = front().filter(|f| f.id != id) else {
        // It was the last one: `nyq` itself reports this and exits.
        roster().failed = failed;
        return;
    };
    let mut s = lock(&front.screen);
    match failed {
        Some(e) => s.print_error(&format!("{id} stopped: {e}")),
        None if saved.is_some() => s.note(&format!("Closed {id}; /resume finds its conversation")),
        None => s.note(&format!("Closed {id}")),
    }
}

/// End every conversation: nyq is quitting.
pub fn quit() {
    let all: Vec<_> = {
        let mut r = roster();
        r.quitting = true;
        r.open()
            .map(|e| (e.screen.clone(), e.commands.clone()))
            .collect()
    };
    for (screen, commands) in all {
        lock(&screen).shut();
        let _ = commands.send(Command::Close);
    }
}

pub fn quitting() -> bool {
    roster().quitting
}

/// Open conversations other than `id`.
fn others(id: Id) -> Vec<Id> {
    roster()
        .open()
        .map(|e| e.row.id)
        .filter(|x| *x != id)
        .collect()
}

/// The other conversations in `me`'s window. None when `me` is not in it
/// (print mode, or a screen on its own).
pub fn peers(me: Id) -> Vec<Row> {
    let rows = rows();
    if !rows.iter().any(|r| r.id == me) {
        return Vec::new();
    }
    rows.into_iter().filter(|r| r.id != me).collect()
}

/// Wait until every conversation but `id` ended. While quitting, not longer
/// than `grace`; returns the ones still running then.
pub async fn wait_for_others(id: Id, grace: Duration) -> Vec<Id> {
    let mut deadline = None;
    loop {
        let left = others(id);
        if left.is_empty() {
            return left;
        }
        if quitting() {
            let end = *deadline.get_or_insert_with(|| Instant::now() + grace);
            if Instant::now() >= end {
                return left;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub fn set_relaunch(r: crate::auto_upgrade::Relaunch) {
    roster().relaunch = Some(r);
}

pub fn take_relaunch() -> Option<crate::auto_upgrade::Relaunch> {
    roster().relaunch.take()
}

pub fn take_failed() -> Option<String> {
    roster().failed.take()
}

/// Sessions of the conversations that ended, in that order.
pub fn take_saved() -> Vec<String> {
    std::mem::take(&mut roster().saved)
}

/// The line above the input when several conversations are open: which one
/// this is, and what the others do. True when one of them waits for the user.
pub fn summary(mut others: Vec<Row>, me: Id, key: Option<&str>) -> Option<(String, bool)> {
    if others.is_empty() {
        return None;
    }
    // The ones that need the user come first, where a narrow line keeps them.
    others.sort_by_key(|r| !r.state.waits());
    let mut parts = vec![me.to_string()];
    parts.extend(others.iter().filter_map(|r| {
        Some(match r.state {
            State::Approval => format!("{} waits for approval", r.id),
            State::Question => format!("{} waits for your answer", r.id),
            State::Working => format!("{} works", r.id),
            State::Finished => format!("{} finished", r.id),
            State::Failed => format!("{} failed", r.id),
            State::Stopped => format!("{} stopped", r.id),
            State::Closing => format!("{} closes", r.id),
            State::Idle => return None,
        })
    }));
    let idle = others.iter().filter(|r| r.state == State::Idle).count();
    if idle > 0 {
        parts.push(format!("{idle} idle"));
    }
    if let Some(key) = key {
        parts.push(format!("{key} switches"));
    }
    Some((parts.join(" · "), others.iter().any(|r| r.state.waits())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u32, state: State) -> Row {
        Row {
            id: Id(n),
            title: String::new(),
            model: String::new(),
            state,
            since: Instant::now(),
        }
    }

    #[test]
    fn a_window_comes_back_as_a_group() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let ids = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        save_group(home, &ids(&["a", "b", "c"]));
        save_group(home, &ids(&["x", "y"]));
        assert_eq!(group_of(home, "b"), ["a", "c"]);
        // One moved to another window, and one that was left alone.
        save_group(home, &ids(&["c", "d"]));
        assert_eq!(group_of(home, "c"), ["d"]);
        assert!(group_of(home, "a").is_empty());
        save_group(home, &ids(&["x"]));
        assert!(group_of(home, "y").is_empty());
        // A damaged file is no group.
        std::fs::write(groups_path(home), "{").unwrap();
        assert!(group_of(home, "c").is_empty());
    }

    #[test]
    fn the_summary_names_who_waits_first() {
        assert_eq!(summary(Vec::new(), Id(1), Some("ctrl+x")), None);
        let (line, waits) = summary(
            vec![
                row(2, State::Working),
                row(3, State::Idle),
                row(4, State::Approval),
            ],
            Id(1),
            Some("ctrl+x"),
        )
        .unwrap();
        assert_eq!(
            line,
            "nyq 1 · nyq 4 waits for approval · nyq 2 works · 1 idle · ctrl+x switches"
        );
        assert!(waits);
        let (line, waits) = summary(vec![row(2, State::Idle)], Id(1), None).unwrap();
        assert_eq!((line.as_str(), waits), ("nyq 1 · 1 idle", false));
    }
}
