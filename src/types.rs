//! Provider-neutral conversation model shared by the agent loop, providers,
//! tools, sessions, and UI.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One entry in the conversation transcript. Sessions persist these verbatim
/// (one JSON object per line), so keep the serde shape stable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
        /// Provenance of internally delivered user-role content (currently
        /// orchestration child reports). Stored with the session, never sent
        /// to the model as anything but the message text itself.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "crate::taint::de_labels"
        )]
        labels: crate::taint::Labels,
    },
    Assistant {
        text: String,
    },
    /// Model reasoning. `encrypted` is an opaque provider blob (Responses API
    /// `encrypted_content`) that must be replayed to keep reasoning continuity.
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        /// Raw JSON arguments string exactly as the model produced it.
        arguments: String,
    },
    ToolResult {
        id: String,
        output: String,
        #[serde(default)]
        is_error: bool,
        /// Provenance (see `crate::taint`). Stored with the session, never
        /// sent to the model; absent in sessions written before it existed.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "crate::taint::de_labels"
        )]
        labels: crate::taint::Labels,
    },
    /// Summary that replaces everything before it (see `Agent::compact`).
    /// Providers send it as a user message; session loading starts here.
    Compaction {
        summary: String,
    },
}

/// How a compaction summary is presented to the model.
pub fn compaction_text(summary: &str) -> String {
    format!(
        "[This conversation was compacted. Summary of everything before this point:]\n\n{summary}"
    )
}

impl Item {
    pub fn user(text: impl Into<String>) -> Self {
        Item::User {
            text: text.into(),
            images: Vec::new(),
            labels: Vec::new(),
        }
    }
}

/// An image attached to a user message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// e.g. `image/png`.
    pub media_type: String,
    /// Base64 (standard alphabet, padded) image bytes.
    pub data: String,
}

impl Image {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }
}

/// A function tool advertised to the model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object for the arguments.
    pub parameters: Value,
}

/// Incremental output while a model response streams.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    Text(String),
    Reasoning(String),
    /// The model started emitting a tool call (arguments still streaming).
    ToolCallStart {
        id: String,
        name: String,
    },
    /// A request failed before any output and will be retried (status text).
    Retrying(String),
    /// Why the retry `Retrying` just announced is needed (see
    /// `provider::failure_cause`), for programs.
    RetryCause(&'static str),
    /// An update to the last `Retrying` text while it waits (status text).
    RetryStatus(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    /// Reasoning tokens, already counted in `output_tokens`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reasoning_tokens: u64,
    /// Input tokens written to the prompt cache (Anthropic), already counted
    /// in `input_tokens` and billed at the cache-write rate.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    /// The provider ran this request in fast mode, at the fast-mode price.
    /// Not kept in totals: their cost adds up from the single requests.
    #[serde(skip)]
    pub fast: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Usage {
    /// Count tokens a server reports only in its total: reasoning left out of
    /// the output count, and billed as output.
    pub fn include_total(&mut self, total: Option<u64>) {
        let counted = self.input_tokens.saturating_add(self.output_tokens);
        let hidden = total.unwrap_or(0).saturating_sub(counted);
        self.output_tokens += hidden;
        // Some servers do give the reasoning count, just not in the output.
        self.reasoning_tokens = self.reasoning_tokens.max(hidden);
    }

    /// Add another response's usage to this running total.
    pub fn add(&mut self, u: &Usage) {
        self.input_tokens += u.input_tokens;
        self.output_tokens += u.output_tokens;
        self.cached_tokens += u.cached_tokens;
        self.reasoning_tokens += u.reasoning_tokens;
        self.cache_write_tokens += u.cache_write_tokens;
    }
}

/// A request for one model response.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub system: &'a str,
    pub items: &'a [Item],
    pub tools: &'a [ToolSpec],
}

/// The completed model response: new transcript items in output order
/// (reasoning, assistant text, tool calls) plus usage if reported.
#[derive(Clone, Debug, Default)]
pub struct Response {
    pub items: Vec<Item>,
    pub usage: Option<Usage>,
    /// The model hit its output limit. `items` is the partial reply and is kept.
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_only_in_the_total_are_output_and_reasoning() {
        let count = |output, reasoning, total| {
            let mut u = Usage {
                input_tokens: 10,
                output_tokens: output,
                reasoning_tokens: reasoning,
                ..Default::default()
            };
            u.include_total(total);
            (u.output_tokens, u.reasoning_tokens)
        };
        assert_eq!(count(5, 0, Some(40)), (30, 25));
        // Reported, but left out of the output count.
        assert_eq!(count(5, 25, Some(40)), (30, 25));
        // Nothing hidden, no total, or a total that is too small.
        assert_eq!(count(5, 2, Some(15)), (5, 2));
        assert_eq!(count(5, 2, None), (5, 2));
        assert_eq!(count(5, 2, Some(3)), (5, 2));
    }
}
