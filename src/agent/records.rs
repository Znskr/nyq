//! What a compaction replaces, saved word for word with the session: turn 3
//! as `M3`, tool call 12 as `T12`, the first replaced summary as `L1`. The
//! model opens them with `read_tool_result`.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::Agent;
use crate::taint::Label;
use crate::tools::artifacts;
use crate::types::Item;

/// Newest tool calls the summary lists by name.
const LISTED: usize = 30;
/// Tool calls the summary request names.
const ASKED: usize = 200;

struct Call {
    number: usize,
    /// Its tool call and result items.
    at: usize,
    result: Option<usize>,
    line: String,
    failed: bool,
}

struct Turn {
    number: usize,
    items: Range<usize>,
    calls: Vec<Call>,
}

/// The turns and calls of a summarized part, numbered.
pub(super) struct Records {
    dir: (PathBuf, String),
    turns: Vec<Turn>,
    /// The number the summary being replaced gets.
    earlier: Option<usize>,
}

impl Records {
    fn new(items: &[Item], dir: (PathBuf, String)) -> Self {
        let highest = |kind| artifacts::highest_record(&dir.0, &dir.1, kind);
        let first = usize::from(matches!(items.first(), Some(Item::Compaction { .. })));
        let earlier = (first == 1).then(|| highest('L') + 1);
        let mut starts: Vec<usize> = (first..items.len())
            .filter(|&i| i == first || super::carry::prompt_text(&items[i]).is_some())
            .collect();
        starts.push(items.len());
        let (mut turn, mut tool) = (highest('M'), highest('T'));
        let turns = starts
            .windows(2)
            .filter(|w| w[0] < w[1])
            .map(|w| {
                turn += 1;
                let calls = (w[0]..w[1]).filter_map(|at| {
                    let Item::ToolCall {
                        id,
                        name,
                        arguments,
                    } = &items[at]
                    else {
                        return None;
                    };
                    tool += 1;
                    // The next one: some servers use the same id every time.
                    let answers = |i: &Item| matches!(i, Item::ToolResult { id: r, .. } if r == id);
                    let result = items[at..].iter().position(answers).map(|n| at + n);
                    let failed = result.is_some_and(|i| {
                        matches!(&items[i], Item::ToolResult { is_error: true, .. })
                    });
                    let what = crate::ui::one_line(&main_argument(arguments), 80);
                    let failure = if failed { " (failed)" } else { "" };
                    Some(Call {
                        number: tool,
                        at,
                        result,
                        line: format!("T{tool} {name}: {what}{failure}"),
                        failed,
                    })
                });
                Turn {
                    number: turn,
                    items: w[0]..w[1],
                    calls: calls.collect(),
                }
            })
            .collect();
        Records {
            dir,
            turns,
            earlier,
        }
    }

    fn calls(&self) -> impl DoubleEndedIterator<Item = &Call> {
        self.turns.iter().flat_map(|t| &t.calls)
    }

    /// The turn an item belongs to.
    pub(super) fn turn_of(&self, item: usize) -> Option<usize> {
        let turn = self.turns.iter().find(|t| t.items.contains(&item));
        turn.map(|t| t.number)
    }

    pub(super) fn highest(&self) -> (usize, usize) {
        let kind = |kind| artifacts::highest_record(&self.dir.0, &self.dir.1, kind);
        (
            self.turns.last().map_or_else(|| kind('M'), |t| t.number),
            self.calls().last().map_or_else(|| kind('T'), |c| c.number),
        )
    }

    pub(super) fn failed(&self) -> Vec<usize> {
        self.calls()
            .filter(|c| c.failed)
            .map(|c| c.number)
            .collect()
    }

    /// For the summary request: what the turns and calls are called.
    pub(super) fn request(&self) -> String {
        let total = self.calls().count();
        let lines: Vec<&str> = self
            .calls()
            .skip(total.saturating_sub(ASKED))
            .map(|c| c.line.as_str())
            .collect();
        if lines.is_empty() {
            return String::new();
        }
        format!(
            "nyq saves every tool call you summarize under the ids below. End an entry with the ids it rests on, \
             like (T12), so the details can be looked up.\n{}",
            lines.join("\n")
        )
    }

    /// For the summary: what is saved and how to open it.
    pub(super) fn section(&self) -> String {
        let (turns, calls) = self.highest();
        let mut saved = vec![format!("turns M1 to M{turns}")];
        if calls > 0 {
            saved.push(format!("tool calls T1 to T{calls}"));
        }
        if let Some(earlier) = self.earlier {
            saved.push(format!("replaced summaries L1 to L{earlier}"));
        }
        let mut out = format!(
            "Everything summarized so far is saved word for word: {}. Open one with {} and its id, such as \
             {{\"id\": \"M{turns}\"}}, or search all of a kind with {{\"id\": \"M\", \"query\": \"text\"}}. Confirm an \
             entry marked [check: …] there before relying on it.",
            saved.join(", "),
            artifacts::TOOL
        );
        let total = self.calls().count();
        for call in self.calls().skip(total.saturating_sub(LISTED)) {
            out.push_str("\n- ");
            out.push_str(&call.line);
        }
        out
    }

    /// Write every record. `earlier` are the untrusted sources of a replaced
    /// summary, which has no labels of its own.
    pub(super) fn save(&self, items: &[Item], earlier: &[Label]) -> Result<()> {
        let write = |id: String, labels: &BTreeSet<&Label>, text: &str| {
            artifacts::store_record(&self.dir.0, &self.dir.1, &id, labels, text)
                .with_context(|| format!("saving {id} before replacing it"))
        };
        for turn in &self.turns {
            let mut text = String::new();
            let mut calls = turn.calls.iter();
            for item in &items[turn.items.clone()] {
                match item {
                    Item::User { text: t, .. } => text.push_str(&format!("User:\n{t}\n\n")),
                    Item::Assistant { text: t } => text.push_str(&format!("Assistant:\n{t}\n\n")),
                    Item::ToolCall { .. } => {
                        let line = calls.next().map_or("", |c| c.line.as_str());
                        text.push_str(&format!("{line}\n\n"));
                    }
                    _ => {}
                }
            }
            let sources = items[turn.items.clone()].iter().flat_map(labels).collect();
            write(format!("M{}", turn.number), &sources, text.trim_end())?;
            for call in &turn.calls {
                let Item::ToolCall { arguments, .. } = &items[call.at] else {
                    continue;
                };
                let result = call.result.map(|i| &items[i]);
                let output = match result {
                    Some(Item::ToolResult { output, .. }) => output.as_str(),
                    _ => "(no result)",
                };
                write(
                    format!("T{}", call.number),
                    &result.into_iter().flat_map(labels).collect(),
                    &format!("{}\nInput: {arguments}\nOutput:\n{output}", call.line),
                )?;
            }
        }
        if let (Some(number), Some(Item::Compaction { summary })) = (self.earlier, items.first()) {
            write(format!("L{number}"), &earlier.iter().collect(), summary)?;
        }
        Ok(())
    }
}

/// Heading of the list of saved records in a summary.
pub(super) const HEADING: &str = "## Saved turns and tool calls";

fn labels(item: &Item) -> &[Label] {
    match item {
        Item::User { labels, .. } | Item::ToolResult { labels, .. } => labels,
        _ => &[],
    }
}

/// The argument that says most about a call: the first text among those that
/// tools name their subject with, else all of them.
fn main_argument(arguments: &str) -> String {
    let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
    ["command", "path", "pattern", "query", "url", "description"]
        .iter()
        .find_map(|key| args[key].as_str())
        .unwrap_or(arguments)
        .to_string()
}

/// Everything `items` say, with the arguments of calls both as sent and as
/// plain text, to look values up in.
pub(super) fn searchable(items: &[Item]) -> String {
    fn strings(value: &serde_json::Value, out: &mut String) {
        match value {
            serde_json::Value::String(s) => {
                out.push_str(s);
                out.push('\n');
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
            serde_json::Value::Object(o) => o.values().for_each(|v| strings(v, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    for item in items {
        match item {
            Item::User { text, .. } | Item::Assistant { text } => out.push_str(text),
            Item::Compaction { summary } => out.push_str(summary),
            Item::ToolResult { output, .. } => out.push_str(output),
            Item::Reasoning { summary, .. } => out.push_str(summary),
            Item::ToolCall {
                name, arguments, ..
            } => {
                out.push_str(name);
                out.push('\n');
                out.push_str(arguments);
                out.push('\n');
                strings(
                    &serde_json::from_str(arguments).unwrap_or_default(),
                    &mut out,
                );
            }
        }
        out.push('\n');
    }
    out
}

impl Agent {
    /// Numbered records for the summarized `items`. None without a saved
    /// session: there is nowhere to keep them.
    pub(super) fn records(&self, items: &[Item]) -> Option<Records> {
        let session = self.session.as_ref()?;
        let home = self.permissions.path.parent();
        let home: &Path = home.filter(|p| !p.as_os_str().is_empty())?;
        let key = artifacts::session_key(Some(&session.id));
        Some(Records::new(items, (home.to_path_buf(), key)))
    }
}
