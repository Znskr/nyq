//! Which signed thinking a request may carry.
//!
//! Claude 5.1 and later sign thinking over everything before it: the system
//! prompt, the tools and every earlier message. A block whose prefix changed,
//! or whose previous thinking block is not the one it was produced after, can
//! fail the whole request with a 400
//! (<https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>).
//!
//! So nyq notes, for every thinking block it receives, a digest of the
//! request that produced it, and sends the block back only behind that same
//! prefix. The digests are taken from the request JSON itself, so whatever
//! changed it (a note, a pruned result, another tool list) is seen here
//! without being announced. They live in memory: a session resumed by another
//! process has none, and its earlier thinking stays out.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::anthropic::{wire_messages, Reasoning, REDACTED, THINKING};
use crate::types::Item;

type Hash = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Bound {
    /// Everything before the block.
    prefix: Hash,
    /// The thinking block sent or produced before it, if any.
    after: Option<Hash>,
}

/// What each thinking block of this process is bound to, by its signature.
/// None: unknown for good (see [`doubt`]).
static BOUND: LazyLock<Mutex<HashMap<Hash, Option<Bound>>>> = LazyLock::new(Default::default);

/// Models that refused thinking which passed the check here: nyq's idea of an
/// unchanged prefix is wrong for them, so they get no thinking back any more.
static REFUSED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn refusing() -> std::sync::MutexGuard<'static, HashSet<String>> {
    REFUSED.lock().unwrap_or_else(|e| e.into_inner())
}

fn model(body: &Value) -> &str {
    body["model"].as_str().unwrap_or_default()
}

fn bound() -> std::sync::MutexGuard<'static, HashMap<Hash, Option<Bound>>> {
    BOUND.lock().unwrap_or_else(|e| e.into_inner())
}

/// A thinking block's identity: its signature or opaque data.
fn thinking_key(block: &Value) -> Option<Hash> {
    let field = match block["type"].as_str()? {
        THINKING => "signature",
        REDACTED => "data",
        _ => return None,
    };
    Some(Sha256::digest(block[field].as_str().unwrap_or_default()).into())
}

/// `value` as the provider compares it: without cache markers.
fn absorb(hash: &mut Sha256, value: &Value) {
    let plain = value.get("cache_control").map(|_| {
        let mut plain = value.clone();
        plain
            .as_object_mut()
            .map(|block| block.remove("cache_control"));
        plain
    });
    // Writing to a digest cannot fail, and neither can printing a `Value`.
    let _ = serde_json::to_writer(&mut *hash, plain.as_ref().unwrap_or(value));
    hash.update([0]);
}

/// A running digest of a request.
#[derive(Clone)]
pub(super) struct Prefix {
    hash: Sha256,
    role: String,
    last: Option<Hash>,
}

impl Prefix {
    /// The system prompt and the tools.
    fn head(body: &Value) -> Self {
        let mut hash = Sha256::new();
        match &body["system"] {
            Value::Array(blocks) => blocks.iter().for_each(|b| absorb(&mut hash, b)),
            system => absorb(&mut hash, system),
        }
        absorb(&mut hash, &body["tools"]);
        Self {
            hash,
            role: String::new(),
            last: None,
        }
    }

    /// The whole request, as sent.
    pub(super) fn of(body: &Value) -> Self {
        let mut prefix = Self::head(body);
        prefix.walk(body["messages"].as_array().map_or(&[], Vec::as_slice));
        prefix
    }

    /// Add `messages`; returns their thinking blocks, in order.
    fn walk(&mut self, messages: &[Value]) -> Vec<(Hash, Bound)> {
        let mut found = Vec::new();
        for message in messages {
            let role = message["role"].as_str().unwrap_or_default();
            if self.role != role {
                self.role = role.to_string();
                absorb(&mut self.hash, &json!({ "role": role }));
            }
            for block in message["content"].as_array().into_iter().flatten() {
                match thinking_key(block) {
                    Some(key) => {
                        let prefix = self.hash.clone().finalize().into();
                        let after = self.last.replace(key);
                        found.push((key, Bound { prefix, after }));
                    }
                    None => absorb(&mut self.hash, block),
                }
            }
        }
        found
    }

    /// Remember what the thinking in `reply`, the answer to this request, is
    /// bound to.
    pub(super) fn bind(mut self, reply: &[Item]) {
        let blocks = self.walk(&wire_messages(reply, Reasoning::Signed));
        let mut bound = bound();
        for (key, now) in blocks {
            if bound.get(&key) != Some(&None) {
                bound.insert(key, Some(now));
            }
        }
    }
}

/// The reply that held this signature or data had a block before it that nyq
/// does not keep, so what comes before it can never be sent again as it was.
pub(super) fn doubt(signature: &str) {
    bound().insert(Sha256::digest(signature).into(), None);
}

/// Which of `found` can go back: an unbroken run up to the newest block whose
/// prefix is unchanged, each produced right after the one before it.
fn provable(found: &[(Hash, Bound)]) -> Vec<bool> {
    let mut keep = vec![false; found.len()];
    let bound = bound();
    let valid = |i: usize| {
        let (key, now) = &found[i];
        let then = bound.get(key).copied().flatten();
        then.filter(|then| then.prefix == now.prefix)
    };
    let mut next = (0..found.len()).rev().find(|&i| valid(i).is_some());
    while let Some(i) = next {
        keep[i] = true;
        next = valid(i)
            .and_then(|b| b.after)
            .and_then(|after| found[..i].iter().rposition(|(key, _)| *key == after))
            .filter(|&at| valid(at).is_some());
    }
    keep
}

/// Take the thinking out of `messages` that `body` (its system prompt and
/// tools) and the messages before it do not prove unchanged.
pub(super) fn keep_provable(body: &Value, messages: &mut Vec<Value>) {
    let refused = refusing().contains(model(body));
    let head = Prefix::head(body);
    // A message that held nothing but thinking goes with it, which changes
    // the prefix of what follows: check again until all that is left holds.
    loop {
        let mut keep = provable(&head.clone().walk(messages));
        if refused {
            keep.fill(false);
        }
        if keep.iter().all(|k| *k) {
            return;
        }
        let mut keep = keep.into_iter();
        let mut kept: Vec<Value> = Vec::with_capacity(messages.len());
        for mut message in std::mem::take(messages) {
            let Value::Array(mut blocks) = message["content"].take() else {
                continue;
            };
            blocks.retain(|b| thinking_key(b).is_none() || keep.next().unwrap_or(false));
            if blocks.is_empty() {
                continue;
            }
            match kept.last_mut().filter(|m| m["role"] == message["role"]) {
                Some(last) => last["content"].as_array_mut().unwrap().extend(blocks),
                None => {
                    message["content"] = blocks.into();
                    kept.push(message);
                }
            }
        }
        *messages = kept;
    }
}

/// Whether the provider refused the request `body` because of its thinking.
/// Nothing ran and nothing was billed, so the caller sends it once more;
/// that model then gets no thinking back for the rest of this process.
pub(super) fn refused(error: &anyhow::Error, body: &Value) -> bool {
    let bad = error.chain().any(|cause| {
        cause
            .downcast_ref::<super::sse::HttpError>()
            .is_some_and(|e| {
                e.status == 400 && e.message.contains("bound to a different conversation")
            })
    });
    let carried = || Prefix::of(body).last.is_some();
    if !bad || !carried() {
        return false;
    }
    refusing().insert(model(body).to_string());
    crate::trace::log("provider", || {
        "earlier thinking was refused; sending the request without it".into()
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn think(signature: &str) -> Item {
        Item::Reasoning {
            id: Some(THINKING.into()),
            summary: String::new(),
            encrypted: Some(signature.into()),
        }
    }

    fn say(text: &str) -> Item {
        Item::Assistant { text: text.into() }
    }

    fn body(system: &str, items: &[Item]) -> Value {
        let mut body = json!({"system": system, "tools": [{"name": "a"}]});
        let mut messages = wire_messages(items, Reasoning::Signed);
        keep_provable(&body, &mut messages);
        body["messages"] = json!(messages);
        body
    }

    fn sent(body: &Value) -> Vec<String> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap())
            .filter_map(|b| b["signature"].as_str().map(str::to_string))
            .collect()
    }

    /// Send `items`, get `reply`, and add it to them.
    fn exchange(system: &str, items: &mut Vec<Item>, reply: Vec<Item>) -> Value {
        let body = body(system, items);
        Prefix::of(&body).bind(&reply);
        items.extend(reply);
        body
    }

    #[test]
    fn thinking_goes_back_only_behind_the_prefix_it_was_produced_after() {
        let mut items = vec![Item::user("one")];
        exchange("s", &mut items, vec![think("p1"), say("a"), think("p2")]);
        items.push(Item::user("two"));
        assert_eq!(sent(&body("s", &items)), ["p1", "p2"]);
        exchange("s", &mut items, vec![think("p3"), say("b")]);
        items.push(Item::user("three"));
        assert_eq!(sent(&body("s", &items)), ["p1", "p2", "p3"]);

        // Another system prompt, or a change to the first message: none.
        assert!(sent(&body("t", &items)).is_empty());
        let mut changed = items.clone();
        changed[0] = Item::user("other");
        assert!(sent(&body("s", &changed)).is_empty());
        // A change to the second message: only what came before it.
        let mut changed = items.clone();
        changed[4] = Item::user("other");
        assert_eq!(sent(&body("s", &changed)), ["p1", "p2"]);
        // Thinking nyq has no record of (a resumed session) stays out.
        let mut unknown = items.clone();
        unknown[1] = think("p-unknown");
        assert_eq!(sent(&body("s", &unknown)), ["p2", "p3"]);
    }

    #[test]
    fn thinking_after_a_change_is_not_joined_to_a_gap() {
        let mut items = vec![Item::user("one")];
        exchange("s", &mut items, vec![think("g1"), say("a")]);
        items.push(Item::user("two"));
        exchange("s", &mut items, vec![think("g2"), say("b")]);
        // The second message changes: the next reply is produced without g2.
        items[3] = Item::user("changed");
        items.push(Item::user("three"));
        let request = exchange("s", &mut items, vec![think("g3"), say("c")]);
        assert_eq!(sent(&request), ["g1"]);
        items.push(Item::user("four"));
        assert_eq!(sent(&body("s", &items)), ["g1", "g3"]);
        // g3 followed g1: where g1 no longer holds, g3 goes alone.
        items[1] = think("g-unknown");
        assert_eq!(sent(&body("s", &items)), ["g3"]);
    }

    #[test]
    fn a_message_of_nothing_but_dropped_thinking_leaves_no_trace() {
        let mut items = vec![Item::user("one")];
        exchange("s", &mut items, vec![think("e1")]);
        items.push(Item::user("two"));
        exchange("s", &mut items, vec![think("e2"), say("b")]);
        items.push(Item::user("three"));
        assert_eq!(sent(&body("s", &items)), ["e1", "e2"]);
        // e2 was produced after a message that is gone without e1.
        items[1] = think("e-unknown");
        let request = body("s", &items);
        assert!(sent(&request).is_empty());
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{request}");
        assert_eq!(messages[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn cache_markers_are_not_part_of_the_prefix() {
        let plain = json!({"system": [{"type": "text", "text": "s"}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]});
        let mut marked = plain.clone();
        marked["system"][0]["cache_control"] = json!({"type": "ephemeral"});
        marked["messages"][0]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        let digest = |b: &Value| Prefix::of(b).hash.finalize();
        assert_eq!(digest(&plain), digest(&marked));
    }
}
