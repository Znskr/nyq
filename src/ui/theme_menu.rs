//! `/theme` picker: the highlighted theme is shown at once, Enter saves it
//! and Esc goes back to the one in use.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub struct ThemeMenu {
    pub filter: String,
    pub selected: usize,
    names: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Show this theme without saving it.
    Preview(String),
    Close,
    Select(String),
}

impl ThemeMenu {
    pub fn new(names: Vec<String>, current: &str) -> Self {
        Self {
            filter: String::new(),
            selected: names.iter().position(|n| n == current).unwrap_or(0),
            names,
        }
    }

    pub fn rows(&self) -> Vec<&str> {
        let q = self.filter.to_ascii_lowercase();
        self.names
            .iter()
            .filter(|n| n.to_ascii_lowercase().contains(&q))
            .map(String::as_str)
            .collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let count = self.rows().len();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => return Action::Close,
            KeyCode::Char('c') if ctrl => return Action::Close,
            KeyCode::Enter => {
                return self
                    .rows()
                    .get(self.selected)
                    .map_or(Action::None, |n| Action::Select(n.to_string()));
            }
            KeyCode::Up => {
                self.selected = self
                    .selected
                    .checked_sub(1)
                    .unwrap_or(count.saturating_sub(1));
            }
            KeyCode::Down => self.selected = (self.selected + 1) % count.max(1),
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
            }
            KeyCode::Char(ch) if super::mode_menu::text_key(key, ch) => {
                self.filter.push(ch);
                self.selected = 0;
            }
            _ => return Action::None,
        }
        self.rows()
            .get(self.selected)
            .map_or(Action::None, |n| Action::Preview(n.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_while_moving_and_filters() {
        let names = ["auto", "dark", "ink"].map(String::from).to_vec();
        let mut m = ThemeMenu::new(names, "dark");
        let mut press = |code| m.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        assert_eq!(press(KeyCode::Down), Action::Preview("ink".into()));
        assert_eq!(press(KeyCode::Down), Action::Preview("auto".into()));
        assert_eq!(press(KeyCode::Up), Action::Preview("ink".into()));
        assert_eq!(press(KeyCode::Char('z')), Action::None);
        assert_eq!(press(KeyCode::Enter), Action::None);
        assert_eq!(press(KeyCode::Backspace), Action::Preview("auto".into()));
        assert_eq!(press(KeyCode::Char('i')), Action::Preview("ink".into()));
        assert_eq!(press(KeyCode::Enter), Action::Select("ink".into()));
        assert_eq!(press(KeyCode::Esc), Action::Close);
    }
}
