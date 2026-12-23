//! OpenAI Responses API: request body, stream parsing, and a provider for any
//! base URL with bearer-key auth (xAI, OpenCode).

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result};
use futures::StreamExt;
use serde_json::{json, Value};

use super::{sse, EventSink, Provider};
use crate::types::{Item, Request, Response, StreamEvent, Usage};

/// Reasoning items produced by the Anthropic Messages protocol carry a
/// signature, not a Responses `encrypted_content`; never replay those here.
pub(crate) fn is_anthropic_reasoning(id: &Option<String>) -> bool {
    matches!(
        id.as_deref(),
        Some(super::anthropic::THINKING | super::anthropic::REDACTED)
    )
}

pub fn body(model: &str, effort: Option<&str>, req: Request<'_>) -> Value {
    let input: Vec<Value> = req.items.iter().filter_map(|item| Some(match item {
        Item::User { text, images, .. } => {
            let mut content = vec![json!({"type":"input_text","text":text})];
            content.extend(images.iter().map(|i| json!({"type":"input_image","detail":"auto","image_url":i.data_url()})));
            json!({"role":"user","content":content})
        }
        Item::Compaction { summary } => json!({"role":"user","content":[{"type":"input_text","text":crate::types::compaction_text(summary)}]}),
        Item::Assistant { text } => json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}),
        Item::Reasoning { id, .. } if is_anthropic_reasoning(id) => return None,
        Item::Reasoning { summary, encrypted: Some(encrypted), .. } => json!({"type":"reasoning","summary":if summary.is_empty() { vec![] } else { vec![json!({"type":"summary_text","text":summary})] },"encrypted_content":encrypted}),
        Item::Reasoning { encrypted: None, .. } => return None,
        Item::ToolCall { id, name, arguments } => json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments}),
        Item::ToolResult { id, output, .. } => {
            let output = crate::prompt::fence_tool_output(req.items, id, output);
            json!({"type":"function_call_output","call_id":id,"output":output})
        }
    })).collect();
    let tools: Vec<_> = req
        .tools
        .iter()
        .map(|t| {
            json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters,"strict":false})
        })
        .collect();
    let mut body = json!({"model":model,"store":false,"stream":true,"instructions":req.system,"input":input,"tools":tools,"tool_choice":"auto","parallel_tool_calls":true,"include":["reasoning.encrypted_content"]});
    if let Some(effort) = effort {
        body["reasoning"] =
            json!({"effort":if effort == "minimal" { "low" } else { effort },"summary":"auto"});
    }
    body
}

pub(crate) fn output_item(item: &Value) -> Option<Item> {
    match item["type"].as_str()? {
        "message" => Some(Item::Assistant {
            text: item["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "output_text" || part["type"] == "refusal")
                .filter_map(|part| part["text"].as_str().or_else(|| part["refusal"].as_str()))
                .collect::<String>(),
        }),
        "function_call" => Some(Item::ToolCall {
            id: sse::string(item, "call_id"),
            name: sse::string(item, "name"),
            arguments: sse::string(item, "arguments"),
        }),
        "reasoning" => Some(Item::Reasoning {
            id: item["id"].as_str().map(str::to_owned),
            summary: item["summary"]
                .as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<String>()
                })
                .unwrap_or_default(),
            encrypted: item["encrypted_content"].as_str().map(str::to_owned),
        }),
        _ => None,
    }
}

/// Read a Responses event stream into a [`Response`]. `label` names the
/// backend in errors.
pub async fn read_stream(
    http: reqwest::Response,
    label: &str,
    on_event: EventSink<'_>,
) -> Result<Response> {
    let mut events = sse::events(sse::checked(http).await?);
    let mut budget = sse::Budget::new(sse::stream_limits());
    let mut items = BTreeMap::new();
    let mut seen: HashSet<u64> = HashSet::new();
    let mut response = Response::default();
    let mut completed = false;
    let mut searches = HashSet::new();
    while let Some(event) = events.next().await {
        let event = event.map_err(sse::event_error)?;
        if event.data.trim() == "[DONE]" {
            break;
        }
        let data: Value = serde_json::from_str(&event.data)?;
        let kind = data["type"].as_str().unwrap_or(&event.event);
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                let piece = sse::string(&data, "delta");
                budget.live_text(label, false, piece.len())?;
                on_event(StreamEvent::Text(piece));
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let piece = sse::string(&data, "delta");
                budget.live_text(label, true, piece.len())?;
                on_event(StreamEvent::Reasoning(piece));
            }
            "response.output_item.added" if data["item"]["type"] == "function_call" => {
                note_output(&mut budget, &mut seen, label, data["output_index"].as_u64())?;
                on_event(StreamEvent::ToolCallStart {
                    id: sse::string(&data["item"], "call_id"),
                    name: sse::string(&data["item"], "name"),
                });
            }
            // Native web search runs server-side: show activity, but it
            // is not a tool call for us to run (and is never replayed).
            "response.output_item.added" | "response.output_item.done"
                if data["item"]["type"] == "web_search_call" =>
            {
                let item = &data["item"];
                let id = sse::string(item, "id");
                let has_query = item["action"]["query"].as_str().is_some();
                if (kind == "response.output_item.added" || has_query)
                    && searches.insert(id.clone())
                {
                    note_output(&mut budget, &mut seen, label, data["output_index"].as_u64())?;
                    on_event(StreamEvent::ToolCallStart {
                        id,
                        name: "web_search".into(),
                    });
                }
            }
            "response.output_item.done" => {
                // A tool call the output limit cut off cannot be run.
                let cut_call = data["item"]["type"] == "function_call"
                    && data["item"]["status"] == "incomplete";
                if let Some(item) = output_item(&data["item"]).filter(|_| !cut_call) {
                    let index = data["output_index"]
                        .as_u64()
                        .context("output item missing output_index")?;
                    note_output(&mut budget, &mut seen, label, Some(index))?;
                    charge(&mut budget, label, &item)?;
                    items.insert(index, item);
                }
            }
            "response.completed" | "response.incomplete"
                if kind == "response.completed" || hit_output_limit(&data) =>
            {
                response.usage = usage_of(&data);
                response.truncated = kind == "response.incomplete";
                completed = true;
                break;
            }
            "response.incomplete" if incomplete_reason(&data) == "content_filter" => {
                return Err(sse::Refused {
                    message: format!("{label}: the content filter blocked the reply"),
                    usage: usage_of(&data),
                }
                .into());
            }
            "response.failed" | "error" | "response.incomplete" => {
                anyhow::bail!("{}", sse::failure(&data))
            }
            _ => {}
        }
    }
    if !completed {
        return Err(sse::IncompleteStream {
            message: format!("{label} stream ended before response.completed"),
        }
        .into());
    }
    response.items = items.into_values().collect();
    Ok(response)
}

/// Whether an incomplete response only ran into its output limit: a finished,
/// cut-off reply rather than a failure.
fn hit_output_limit(data: &Value) -> bool {
    incomplete_reason(data) == "max_output_tokens"
}

fn incomplete_reason(data: &Value) -> &str {
    data["response"]["incomplete_details"]["reason"]
        .as_str()
        .unwrap_or_default()
}

/// The usage a finished response reports.
fn usage_of(data: &Value) -> Option<Usage> {
    let usage = &data["response"]["usage"];
    if usage.is_null() {
        return None;
    }
    let mut counted = Usage {
        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
        cached_tokens: usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
        reasoning_tokens: usage["output_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .unwrap_or(0),
        ..Default::default()
    };
    counted.include_total(usage["total_tokens"].as_u64());
    Some(counted)
}

/// Count a new output index, or one item when the event has no index.
fn note_output(
    budget: &mut sse::Budget,
    seen: &mut HashSet<u64>,
    label: &str,
    index: Option<u64>,
) -> Result<()> {
    let Some(index) = index else {
        return budget.item(label);
    };
    budget.check_index(label, "output", index)?;
    if seen.insert(index) {
        budget.item(label)?;
    }
    Ok(())
}

fn charge(budget: &mut sse::Budget, label: &str, item: &Item) -> Result<()> {
    match item {
        Item::Assistant { text } => budget.text(label, false, text.len()),
        Item::Reasoning {
            summary, encrypted, ..
        } => {
            budget.text(label, true, summary.len())?;
            if let Some(blob) = encrypted {
                budget.text(label, true, blob.len())?;
            }
            Ok(())
        }
        Item::ToolCall { arguments, .. } => budget.tool_arguments(label, 0, arguments.len()),
        _ => Ok(()),
    }
}

/// A Responses API endpoint at `{base_url}/responses` with a bearer key.
pub struct ResponsesProvider {
    pub label: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub effort: Option<String>,
    /// Extra request headers (client identification, conversation id).
    pub headers: Vec<(String, String)>,
}

impl ResponsesProvider {
    pub async fn send(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        let body = body(&self.model, self.effort.as_deref(), req);
        let (mut request, header_timeout) = super::json_request(
            crate::http::authed_client()
                .post(format!("{}/responses", self.base_url.trim_end_matches('/')))
                .header("accept", "text/event-stream"),
            &body,
        )?;
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        for (k, v) in &self.headers {
            request = request.header(k, v);
        }
        let response = crate::http::send_with_header_timeout(request, header_timeout).await?;
        read_stream(response, &self.label, on_event).await
    }
}

#[async_trait::async_trait]
impl Provider for ResponsesProvider {
    fn name(&self) -> &str {
        &self.label
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn set_model(&mut self, model: String) {
        self.model = model;
    }
    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }
    fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort.filter(|e| e != "auto");
    }
    fn fork(&self) -> Box<dyn Provider> {
        Box::new(Self {
            label: self.label.clone(),
            base_url: self.base_url.clone(),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            headers: self.headers.clone(),
        })
    }
    async fn stream(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        self.send(req, on_event).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::sse::tests::{events, server};

    #[tokio::test]
    async fn generic_endpoint() {
        let body = events(&[
            json!({"type":"response.reasoning_text.delta","delta":"hm"}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c1","name":"read_file"}}),
            json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":"{\"path\":\"a\"}"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"ok"}]}}),
            json!({"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":2}}}),
        ]);
        let (url, mut requests, task) = server(vec![(200, body)]).await;
        let mut provider = ResponsesProvider {
            label: "xai".into(),
            base_url: format!("{url}/v1"),
            api_key: Some("k".into()),
            model: "grok".into(),
            effort: None,
            headers: vec![("User-Agent".into(), "nyq/test".into())],
        };
        provider.set_effort(Some("high".into()));
        let items = [
            Item::user("hi"),
            Item::Reasoning {
                id: Some(crate::provider::anthropic::THINKING.into()),
                summary: "x".into(),
                encrypted: Some("sig".into()),
            },
        ];
        let mut seen = Vec::new();
        let response = provider
            .stream(
                Request {
                    system: "sys",
                    items: &items,
                    tools: &[],
                },
                &mut |e| seen.push(e),
            )
            .await
            .unwrap();
        assert_eq!(
            response.items,
            vec![
                Item::Assistant { text: "ok".into() },
                Item::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"a\"}".into()
                }
            ]
        );
        assert_eq!(seen[0], StreamEvent::Reasoning("hm".into()));
        let request = requests.recv().await.unwrap();
        let lower = request.to_lowercase();
        assert!(lower.starts_with("post /v1/responses "));
        assert!(
            lower.contains("authorization: bearer k") && lower.contains("user-agent: nyq/test")
        );
        let sent: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(sent["reasoning"]["effort"], "high");
        assert!(sent.get("text").is_none());
        // Anthropic thinking signatures are not replayed as encrypted reasoning.
        assert_eq!(sent["input"].as_array().unwrap().len(), 1);
        task.await.unwrap();
    }

    async fn capped(
        body: String,
        limits: crate::settings::ProviderStreamLimits,
    ) -> anyhow::Result<Response> {
        let (url, _requests, task) = server(vec![(200, body)]).await;
        let provider = ResponsesProvider {
            label: "xai".into(),
            base_url: url,
            api_key: None,
            model: "m".into(),
            effort: None,
            headers: Vec::new(),
        };
        let result = crate::provider::sse::STREAM_LIMITS_OVERRIDE
            .scope(
                limits,
                provider.stream(
                    Request {
                        system: "",
                        items: &[],
                        tools: &[],
                    },
                    &mut |_| {},
                ),
            )
            .await;
        task.await.unwrap();
        result
    }

    #[tokio::test]
    async fn stream_caps_reject_runaway_output() {
        let err = capped(
            events(&[
                json!({"type":"response.output_text.delta","delta":"hello"}),
                json!({"type":"response.completed","response":{}}),
            ]),
            crate::settings::ProviderStreamLimits {
                max_assistant_bytes: 4,
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("assistant text"), "{err}");

        let err = capped(
            events(&[json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "c",
                    "name": "read",
                    "arguments": "abcdef"
                }
            })]),
            crate::settings::ProviderStreamLimits {
                max_tool_arguments_bytes: 4,
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("per-tool-call argument"), "{err}");

        let err = capped(
            events(&[json!({
                "type": "response.output_item.done",
                "output_index": 4,
                "item": {"type": "message", "content": [{"type": "output_text", "text": "ok"}]}
            })]),
            crate::settings::ProviderStreamLimits {
                max_items: 4,
                ..Default::default()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("output index 4"), "{err}");
    }
}
