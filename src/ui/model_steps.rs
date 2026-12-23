//! The steps after a model is chosen in the switcher: its reasoning effort,
//! then its speed, each only when the model offers a choice.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::models::{ModelArgs, ModelChoice};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Effort,
    Speed,
}

pub struct Steps {
    pub choice: ModelChoice,
    /// The steps this model has; `at` is the one on screen.
    steps: Vec<Step>,
    at: usize,
    pub selected: usize,
    effort: Option<String>,
    /// Fast mode is on for this very model.
    fast: bool,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    /// Back to the list of models.
    Back,
    Close,
    /// Use the model with these options.
    Done(ModelArgs),
}

impl Steps {
    /// None when the model has nothing to choose. `effort` is the one in use
    /// and `fast` whether this model already runs fast.
    pub fn new(choice: ModelChoice, effort: Option<&str>, fast: bool) -> Option<Self> {
        let mut steps = Vec::new();
        if !choice.efforts.is_empty() {
            steps.push(Step::Effort);
        }
        if offers_fast(&choice) {
            steps.push(Step::Speed);
        }
        if steps.is_empty() {
            return None;
        }
        let mut new = Self {
            choice,
            steps,
            at: 0,
            selected: 0,
            effort: effort.map(str::to_string),
            fast,
        };
        new.select_current();
        Some(new)
    }

    fn select_current(&mut self) {
        self.selected = match self.steps[self.at] {
            Step::Effort => self
                .effort
                .as_ref()
                .and_then(|e| self.choice.efforts.iter().position(|x| x == e))
                .map_or(0, |i| i + 1),
            Step::Speed => usize::from(self.fast),
        };
    }

    pub fn title(&self) -> &'static str {
        match self.steps[self.at] {
            Step::Effort => "Reasoning effort",
            Step::Speed => "Speed",
        }
    }

    /// The rows of this step, each with what it means.
    pub fn rows(&self) -> Vec<(&str, &'static str)> {
        match self.steps[self.at] {
            Step::Effort => std::iter::once(("auto", "Model default"))
                .chain(self.choice.efforts.iter().map(|e| (e.as_str(), "")))
                .collect(),
            Step::Speed => vec![
                ("normal", "Standard price"),
                ("fast", "Faster inference, at a higher price"),
            ],
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        let count = self.rows().len();
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Action::Close,
            KeyCode::Esc if self.at == 0 => Action::Back,
            KeyCode::Esc => {
                self.at -= 1;
                self.select_current();
                Action::None
            }
            KeyCode::Up => {
                self.selected = (self.selected + count - 1) % count;
                Action::None
            }
            KeyCode::Down => {
                self.selected = (self.selected + 1) % count;
                Action::None
            }
            KeyCode::Enter => self.accept(),
            _ => Action::None,
        }
    }

    fn accept(&mut self) -> Action {
        let row = self.rows()[self.selected].0.to_string();
        let mut fast = None;
        match self.steps[self.at] {
            Step::Effort => self.effort = Some(row),
            // Another model starts at its normal speed by itself.
            Step::Speed => fast = Some(row == "fast").filter(|on| *on != self.fast),
        }
        if self.at + 1 < self.steps.len() {
            self.at += 1;
            self.select_current();
            return Action::None;
        }
        Action::Done(ModelArgs {
            query: String::new(),
            effort: self
                .effort
                .clone()
                .filter(|_| self.steps[0] == Step::Effort),
            fast,
        })
    }
}

fn offers_fast(choice: &ModelChoice) -> bool {
    crate::provider::listed_fast(&choice.provider, &choice.model)
}

/// What the switcher says about a model's speed: `Fast` for one that always
/// runs fast, `Fast mode` for one that can.
pub fn speed_label(choice: &ModelChoice) -> String {
    let always = choice.model.to_ascii_lowercase().ends_with("-fast");
    [(always, "Fast"), (offers_fast(choice), "Fast mode")]
        .into_iter()
        .filter_map(|(is, label)| is.then_some(label))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(s: &mut Steps, code: KeyCode) -> Action {
        s.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// A provider name of this test's own: listings are shared by all tests.
    fn model(efforts: &[&str], fast: bool) -> ModelChoice {
        let provider = "steps-test";
        crate::provider::remember_listing(provider, vec!["quick".into()], vec!["quick".into()]);
        ModelChoice {
            provider: provider.into(),
            model: if fast { "quick" } else { "plain" }.into(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            ..Default::default()
        }
    }

    fn done(effort: Option<&str>, fast: Option<bool>) -> Action {
        Action::Done(ModelArgs {
            query: String::new(),
            effort: effort.map(str::to_string),
            fast,
        })
    }

    #[test]
    fn effort_then_speed_and_back() {
        assert!(Steps::new(model(&[], false), None, false).is_none());

        let mut s = Steps::new(model(&["low", "high"], true), Some("high"), false).unwrap();
        assert_eq!(s.title(), "Reasoning effort");
        assert_eq!(s.rows()[s.selected].0, "high");
        press(&mut s, KeyCode::Up);
        assert_eq!(press(&mut s, KeyCode::Enter), Action::None);
        assert_eq!(s.title(), "Speed");
        // Back to the effort, with what was chosen there.
        press(&mut s, KeyCode::Esc);
        assert_eq!(s.rows()[s.selected].0, "low");
        press(&mut s, KeyCode::Enter);
        press(&mut s, KeyCode::Down);
        assert_eq!(press(&mut s, KeyCode::Enter), done(Some("low"), Some(true)));

        // Only the steps the model has.
        let mut s = Steps::new(model(&["low"], false), None, false).unwrap();
        assert_eq!(press(&mut s, KeyCode::Enter), done(Some("auto"), None));
        assert_eq!(press(&mut s, KeyCode::Esc), Action::Back);
        let mut s = Steps::new(model(&[], true), Some("high"), true).unwrap();
        assert_eq!((s.title(), s.selected), ("Speed", 1));
        press(&mut s, KeyCode::Up);
        assert_eq!(press(&mut s, KeyCode::Enter), done(None, Some(false)));
    }

    #[test]
    fn labels_say_always_or_optional() {
        assert_eq!(speed_label(&model(&[], true)), "Fast mode");
        assert_eq!(speed_label(&model(&[], false)), "");
        let always = ModelChoice {
            model: "grok-code-fast".into(),
            ..Default::default()
        };
        assert_eq!(speed_label(&always), "Fast");
    }
}
