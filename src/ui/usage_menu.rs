//! The `/usage` panel: totals of a period and its models, with details.

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::menu::{matches, List};
use super::picker::Choice;
use super::statusline::tokens;
use crate::usage::{self, Period, Report, Total};

const PERIODS: [(Period, &str); 5] = [
    (Period::Today, "Today"),
    (Period::Day, "24h"),
    (Period::Week, "7d"),
    (Period::ThisMonth, "Month"),
    (Period::Month, "30d"),
];

pub struct UsageMenu {
    home: PathBuf,
    period: usize,
    report: Report,
    error: Option<String>,
    pub list: List,
    /// The model whose details are shown.
    open: Option<(String, String)>,
}

impl UsageMenu {
    pub fn new(home: PathBuf) -> Self {
        let mut m = Self {
            home,
            period: 2,
            report: Report::default(),
            error: None,
            list: List::default(),
            open: None,
        };
        m.load();
        m
    }

    /// Read the log again.
    fn load(&mut self) {
        self.error = None;
        self.report = usage::read(&self.home, PERIODS[self.period].0).unwrap_or_else(|e| {
            self.error = Some(format!("{e:#}"));
            Report::default()
        });
    }

    pub fn tabs(&self) -> impl Iterator<Item = (&'static str, bool)> + '_ {
        PERIODS
            .iter()
            .enumerate()
            .map(|(i, (_, name))| (*name, i == self.period))
    }

    /// The title, or the model whose details are shown.
    pub fn title(&self) -> String {
        match &self.open {
            Some((provider, model)) => format!("{provider}/{model}"),
            None => "Usage".into(),
        }
    }

    pub fn detailed(&self) -> bool {
        self.open.is_some()
    }

    /// Models under the filter, most tokens first.
    fn models(&self) -> Vec<(&(String, String), &Total)> {
        let words = self.list.words();
        let mut all: Vec<_> = self
            .report
            .models
            .iter()
            .filter(|((p, m), _)| matches(&format!("{p}/{m}"), &words))
            .collect();
        all.sort_by_key(|(_, t)| std::cmp::Reverse(t.input + t.output));
        all
    }

    fn share(&self, t: &Total) -> String {
        let all: u64 = self
            .report
            .models
            .values()
            .map(|t| t.input + t.output)
            .sum();
        percent(t.input + t.output, all)
    }

    pub fn rows(&self) -> Vec<Choice> {
        let row = |label: &str, tag: String| Choice {
            label: label.into(),
            tag,
        };
        if let Some(e) = &self.error {
            return vec![row(e, String::new())];
        }
        if let Some(open) = &self.open {
            let none = Total::default();
            let t = self.report.models.get(open).unwrap_or(&none);
            let mut rows = vec![
                row("Requests", t.requests.to_string()),
                row("Share of tokens", self.share(t)),
                row("Input", tokens(t.input)),
                row(
                    "  from the cache",
                    format!("{} ({})", tokens(t.cached), percent(t.cached, t.input)),
                ),
                row("  written to the cache", tokens(t.cache_write)),
                row("Output", tokens(t.output)),
                row("  reasoning", tokens(t.reasoning)),
                row("Estimated cost", cost(t)),
            ];
            if t.unknown > 0 {
                rows.push(row("Requests without a known price", t.unknown.to_string()));
            }
            return rows;
        }
        let models = self.models();
        if models.is_empty() {
            return vec![row("No usage recorded here.", String::new())];
        }
        let tag = |t: &Total| {
            format!(
                "{} req · {} in · {} out · {} · {}",
                t.requests,
                tokens(t.input),
                tokens(t.output),
                self.share(t),
                cost(t)
            )
        };
        models
            .iter()
            .map(|((p, m), t)| row(&format!("{p}/{m}"), tag(t)))
            .collect()
    }

    /// True when it is to close.
    pub fn on_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return true,
            KeyCode::Esc if self.open.take().is_none() => return true,
            KeyCode::Esc => {}
            KeyCode::Char('r') if ctrl => self.load(),
            KeyCode::Tab | KeyCode::Right => self.go(1),
            KeyCode::BackTab | KeyCode::Left => self.go(PERIODS.len() - 1),
            KeyCode::Enter if self.open.is_some() => self.open = None,
            KeyCode::Enter => {
                self.open = self
                    .models()
                    .get(self.list.selected)
                    .map(|(name, _)| (*name).clone());
            }
            _ if self.open.is_some() => {}
            _ => {
                let count = self.models().len();
                self.list.on_key(key, count, 0);
            }
        }
        false
    }

    fn go(&mut self, by: usize) {
        self.period = (self.period + by) % PERIODS.len();
        self.list.selected = 0;
        self.load();
    }
}

fn percent(part: u64, all: u64) -> String {
    match all {
        0 => "0%".into(),
        _ => format!("{:.0}%", part as f64 * 100.0 / all as f64),
    }
}

fn cost(t: &Total) -> String {
    if t.subscription == t.requests && t.requests > 0 {
        "subscription".into()
    } else if t.unknown + t.subscription == t.requests && t.requests > 0 {
        "price unknown".into()
    } else {
        format!("${:.2}", t.cost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_filter_and_details() {
        let home = tempfile::tempdir().unwrap();
        let line = |days: i64, model: &str, input: u64| {
            serde_json::json!({
                "ts": chrono::Utc::now() - chrono::Duration::days(days),
                "session": "s", "provider": "p", "model": model,
                "input": input, "cached": input / 2, "output": 0, "cost_usd": 0.5,
            })
            .to_string()
        };
        let log = [
            line(0, "small", 100),
            line(0, "big", 300),
            line(20, "old", 5),
        ]
        .join("\n");
        std::fs::write(home.path().join("usage.jsonl"), log + "\n").unwrap();
        let mut m = UsageMenu::new(home.path().into());
        let labels = |m: &UsageMenu| m.rows().into_iter().map(|r| r.label).collect::<Vec<_>>();
        let press = |m: &mut UsageMenu, code| m.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        assert_eq!(labels(&m), ["p/big", "p/small"]);
        press(&mut m, KeyCode::Left);
        press(&mut m, KeyCode::Left);
        press(&mut m, KeyCode::Left);
        assert_eq!(labels(&m).len(), 3, "30 days, around the end");
        press(&mut m, KeyCode::Char('s'));
        assert_eq!(labels(&m), ["p/small"]);
        press(&mut m, KeyCode::Enter);
        assert_eq!(m.title(), "p/small");
        let rows = m.rows();
        assert!(rows.iter().any(|r| r.tag == "50 (50%)"));
        assert!(!press(&mut m, KeyCode::Esc), "back to the list first");
        assert!(press(&mut m, KeyCode::Esc));
    }
}
