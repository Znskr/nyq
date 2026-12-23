//! A list to choose one row from, with a filter, for commands that ask (see
//! `Tui::choose`).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::oneshot;

use super::menu::{matches, List};

pub struct Choice {
    pub label: String,
    /// Shown at the right end of the row.
    pub tag: String,
}

pub struct Picker {
    pub title: String,
    /// What Enter does, for the key hints.
    pub action: &'static str,
    rows: Vec<Choice>,
    pub list: List,
    reply: Option<oneshot::Sender<Option<usize>>>,
}

impl Picker {
    pub fn new(
        title: &str,
        action: &'static str,
        rows: Vec<Choice>,
        reply: oneshot::Sender<Option<usize>>,
    ) -> Self {
        Self {
            title: title.into(),
            action,
            rows,
            list: List::default(),
            reply: Some(reply),
        }
    }

    /// The rows under the filter, with their numbers.
    pub fn visible(&self) -> Vec<(usize, &Choice)> {
        let words = self.list.words();
        let mut rows: Vec<_> = self.rows.iter().enumerate().collect();
        rows.retain(|(_, c)| matches(&c.label, &words));
        rows
    }

    /// True once it is answered or closed.
    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let visible = self.visible();
        let answer = match key.code {
            KeyCode::Esc => None,
            KeyCode::Char('c') if ctrl => None,
            KeyCode::Enter => match visible.get(self.list.selected) {
                Some((i, _)) => Some(*i),
                None => return false,
            },
            // There is only one group.
            KeyCode::Tab | KeyCode::BackTab => return false,
            _ => {
                let count = visible.len();
                self.list.on_key(key, count, 0);
                return false;
            }
        };
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(answer);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_and_answers_with_the_row() {
        let rows = ["everything", "fix the parser", "fix the docs"].map(|l| Choice {
            label: l.into(),
            tag: String::new(),
        });
        let (tx, mut rx) = oneshot::channel();
        let mut p = Picker::new("Fork", "Fork", rows.into(), tx);
        let mut key = |code| p.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        for c in "fix".chars() {
            assert!(!key(KeyCode::Char(c)));
        }
        key(KeyCode::Down);
        assert!(key(KeyCode::Enter));
        assert_eq!(rx.try_recv(), Ok(Some(2)));
    }
}
