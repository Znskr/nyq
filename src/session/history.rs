//! What a saved session holds beyond the part that is resumed: its turns
//! before each compaction, a copy of it up to the last finished turn, and the
//! messages that were still waiting when nyq stopped.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use super::{Meta, Session, TAINT_FIELD};
use crate::types::{Image, Item};

/// Items a compaction keeps are looked for among this many.
const MAX_KEPT: usize = 400;

/// An item and where its line begins in the transcript. Events that have an
/// `at` (see `crate::events`) refer to these.
pub struct Stored {
    pub at: u64,
    pub item: Item,
}

/// A transcript in parts, oldest first. Every part but the first begins with
/// the compaction that ended the one before it.
pub struct History {
    pub parts: Vec<Vec<Stored>>,
    /// Lines that could not be read.
    pub damaged: usize,
}

impl History {
    /// The first part a resumed conversation shows: the turns since the
    /// latest compaction, or with none since then the ones before it.
    pub fn shown_from(&self) -> usize {
        let last = self.parts.len() - 1;
        let turns = self.parts[last]
            .iter()
            .any(|s| matches!(s.item, Item::User { .. }));
        last - usize::from(!turns && last > 0)
    }
}

pub fn read(path: &Path) -> Result<History> {
    let parsed = super::parse_items(&super::read_private_bytes(path)?);
    let mut parts = vec![Vec::new()];
    for (item, at) in parsed.items.into_iter().zip(parsed.offsets) {
        if matches!(item, Item::Compaction { .. }) {
            parts.push(Vec::new());
        }
        if let Some(part) = parts.last_mut() {
            let at = at as u64;
            part.push(Stored { at, item });
        }
    }
    // A compaction saves the newest items again after its summary.
    for i in (1..parts.len()).rev() {
        let (before, after) = parts.split_at_mut(i);
        let (old, new) = (&before[i - 1], &mut after[0]);
        let most = old.len().min(new.len() - 1).min(MAX_KEPT);
        let same = |k: &usize| {
            let mut pairs = old[old.len() - k..].iter().zip(&new[1..]);
            pairs.all(|(a, b)| a.item == b.item)
        };
        let kept = (1..=most).rev().find(same).unwrap_or(0);
        new.drain(1..=kept);
    }
    Ok(History {
        parts,
        damaged: parsed.skipped.len(),
    })
}

/// Copy a session another conversation has open, up to its last finished
/// turn, into a new one. Returns the new session's id.
pub fn fork(dir: &Path, meta: &Meta, cwd: &Path) -> Result<String> {
    let data = super::read_private_bytes(&meta.path)?;
    let parsed = super::parse_items(&data);
    let mut items: Vec<(usize, Item)> = parsed.offsets.into_iter().zip(parsed.items).collect();
    if crate::events::turn_running(&meta.path) != Some(false) {
        let began = crate::events::turn_began_at(&meta.path);
        let last_prompt = || {
            items
                .iter()
                .rfind(|(_, i)| matches!(i, Item::User { .. }))
                .map_or(0, |(at, _)| *at as u64)
        };
        let end = began.unwrap_or_else(last_prompt);
        items.retain(|(at, _)| (*at as u64) < end);
    }
    while matches!(items.last(), Some((_, Item::User { .. }))) {
        items.pop();
    }
    if let Some(i) = items
        .iter()
        .rposition(|(_, i)| matches!(i, Item::Compaction { .. }))
    {
        items.drain(..i);
    }
    if items.is_empty() {
        bail!("its first turn has not finished yet; it can be forked after that");
    }
    let mut copy = Session::create(dir, cwd, &meta.model)?;
    for (_, item) in &items {
        copy.append(item)?;
    }
    if let Some(prefs) = &meta.prefs {
        copy.set_prefs(prefs)?;
    }
    if meta.title != super::UNTITLED {
        copy.set_title(&meta.title)?;
    }
    if let Some(state) = super::latest_workset(&data) {
        copy.save_workset(state)?;
    }
    for record in super::intent_records(&data) {
        copy.append_intent(&record)?;
    }
    // What came from outside stays marked as such.
    let (permissions, _) = super::latest_permissions(&data, &meta.id);
    copy.save_taint(&crate::taint::ledger_from(
        permissions.as_ref().and_then(|p| p.get(TAINT_FIELD)),
    ))?;
    copy.flush()?;
    if let Some(home) = dir.parent() {
        crate::tools::artifacts::copy_session(home, &meta.id, &copy.id)?;
    }
    crate::subagents::copy_all(&meta.path, &copy.path)?;
    Ok(copy.id.clone())
}

/// A message sent while a turn ran and not delivered yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unsent {
    pub text: String,
    /// The images its `[Image #N]` tokens stand for: number, label, image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<(usize, String, Image)>,
}

/// `<id>.jsonl` → `<id>.queue`, removed once nothing waits.
pub fn queue_path(session: &Path) -> PathBuf {
    session.with_extension("queue")
}

/// Replace what is saved as waiting for a session.
pub fn save_queue(session: &Path, waiting: &[Unsent]) -> std::io::Result<()> {
    let path = queue_path(session);
    if waiting.is_empty() {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    super::write_private(&path, &serde_json::to_vec(waiting)?)
}

/// What waited when nyq stopped.
pub fn saved_queue(session: &Path) -> Vec<Unsent> {
    crate::tools::safeio::open_read_private(&queue_path(session), false)
        .ok()
        .and_then(|f| serde_json::from_reader(std::io::BufReader::new(f)).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(text: &str) -> Item {
        Item::Assistant { text: text.into() }
    }

    fn texts(part: &[Stored]) -> Vec<&str> {
        part.iter()
            .map(|s| match &s.item {
                Item::User { text, .. } | Item::Assistant { text } => text.as_str(),
                _ => "-",
            })
            .collect()
    }

    fn session(dir: &Path, items: &[Item]) -> Session {
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        items.iter().for_each(|i| s.append(i).unwrap());
        s
    }

    #[test]
    fn parts_end_at_compactions_and_hold_nothing_twice() {
        let dir = tempfile::tempdir().unwrap();
        let summary = Item::Compaction {
            summary: "s".into(),
        };
        let mut s = session(
            dir.path(),
            &[
                Item::user("one"),
                answer("1"),
                Item::user("two"),
                answer("2"),
                summary.clone(),
                Item::user("two"),
                answer("2"),
            ],
        );
        let h = read(&s.path).unwrap();
        assert_eq!(h.parts.len(), 2);
        assert_eq!(texts(&h.parts[0]), ["one", "1", "two", "2"]);
        assert_eq!(texts(&h.parts[1]), ["-"]);
        assert_eq!(h.shown_from(), 0, "no turn since the compaction");
        assert!(h.parts[0][0].at > 0 && h.parts[0][0].at < h.parts[1][0].at);
        s.append(&Item::user("three")).unwrap();
        let h = read(&s.path).unwrap();
        assert_eq!(texts(&h.parts[1]), ["-", "three"]);
        assert_eq!(h.shown_from(), 1);
    }

    #[test]
    fn a_fork_of_an_open_session_ends_with_its_last_finished_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path(), &[Item::user("one")]);
        let id = s.id.clone();
        let meta = || super::super::find(dir.path(), &id, Path::new("/w")).unwrap();
        let first = fork(dir.path(), &meta(), Path::new("/w")).unwrap_err();
        assert!(first.to_string().contains("not finished"), "{first}");
        for i in [answer("1"), Item::user("two"), answer("half")] {
            s.append(&i).unwrap();
        }
        let copied = fork(dir.path(), &meta(), Path::new("/new")).unwrap();
        assert!(super::super::is_open(&s.path), "the original stays open");
        let (copy, m, items) = super::super::load(dir.path(), &copied, Path::new("/new")).unwrap();
        assert_eq!(items, [Item::user("one"), answer("1")]);
        assert_ne!(copy.id, s.id);
        assert_eq!(
            (m.title.as_str(), m.cwd.as_path()),
            ("one", Path::new("/new"))
        );
        assert_eq!(super::super::open_by(&s.path), Some(std::process::id()));
        assert_eq!(super::super::open_by(Path::new("/nowhere")), None);
    }

    #[test]
    fn waiting_messages_are_kept_until_none_wait() {
        let dir = tempfile::tempdir().unwrap();
        let s = session(dir.path(), &[Item::user("one")]);
        let image = Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let waiting = [Unsent {
            text: "look [Image #2]".into(),
            images: vec![(2, "a.png".into(), image)],
        }];
        save_queue(&s.path, &waiting).unwrap();
        assert_eq!(saved_queue(&s.path), waiting);
        save_queue(&s.path, &[]).unwrap();
        save_queue(&s.path, &[]).unwrap();
        assert!(saved_queue(&s.path).is_empty() && !queue_path(&s.path).exists());
        // It goes with the session.
        save_queue(&s.path, &waiting).unwrap();
        let (id, queue) = (s.id.clone(), queue_path(&s.path));
        drop(s);
        super::super::delete(dir.path(), &id, Path::new("/w")).unwrap();
        assert!(!queue.exists());
    }

    #[test]
    fn a_session_moves_with_the_folder_it_is_opened_in() {
        let dir = tempfile::tempdir().unwrap();
        let (here, there) = (Path::new("/w"), Path::new("/there"));
        let mut s = session(dir.path(), &[Item::user("one")]);
        let id = s.id.clone();
        s.set_workspace(there).unwrap();
        drop(s);
        let find = |cwd| super::super::find(dir.path(), "last", cwd);
        assert!(find(here).is_err());
        assert_eq!(find(there).unwrap().id, id);
        // A changed model and a cleared transcript keep it there.
        let (mut s, m, items) = super::super::load(dir.path(), &id, there).unwrap();
        assert_eq!((m.cwd.as_path(), items.len()), (there, 1));
        s.clear_transcript().unwrap();
        drop(s);
        assert_eq!(find(there).unwrap().id, id);
    }
}
