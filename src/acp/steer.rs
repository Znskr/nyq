//! Steering: a `session/prompt` with `_meta.nyq.steer` joins the turn that is
//! running instead of waiting for its end. The agent takes the message before
//! its next model request, and the request is answered when the turn ends.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;

use agent_client_protocol as sdk;
use sdk::schema::v1 as acp;
use tokio::sync::oneshot;

use super::{lock, nyq_meta};

/// The largest steering message.
const MAX_BYTES: usize = 64 * 1024;

/// How the turn left a steering message.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    /// The model got it; the turn's stop reason.
    Absorbed(acp::StopReason),
    /// The turn was cancelled first.
    Dropped,
    /// The turn ended by itself first.
    Missed,
}

struct Message {
    id: u64,
    text: String,
    sender: oneshot::Sender<Fate>,
}

#[derive(Default)]
struct Queue {
    next: u64,
    waiting: VecDeque<Message>,
    taken: Vec<oneshot::Sender<Fate>>,
}

/// The steering messages of one session. There is a queue only while a turn
/// runs that can take them.
#[derive(Default)]
pub(super) struct Steers(Mutex<Option<Queue>>);

impl Steers {
    /// Accept messages until the returned turn ends or is dropped.
    pub(super) fn open(&self) -> Turn<'_> {
        *lock(&self.0) = Some(Queue::default());
        Turn(self)
    }

    /// Messages for the next model request, oldest first.
    pub(super) fn take(&self) -> Vec<String> {
        let mut queue = lock(&self.0);
        let Some(queue) = queue.as_mut() else {
            return Vec::new();
        };
        let mut texts = Vec::new();
        for message in queue.waiting.drain(..) {
            queue.taken.push(message.sender);
            texts.push(message.text);
        }
        texts
    }

    fn send(&self, text: String) -> Option<(u64, oneshot::Receiver<Fate>)> {
        let mut queue = lock(&self.0);
        let queue = queue.as_mut()?;
        let (sender, fate) = oneshot::channel();
        queue.next += 1;
        let id = queue.next;
        queue.waiting.push_back(Message { id, text, sender });
        Some((id, fate))
    }

    #[cfg(test)]
    pub(super) fn has_waiting(&self) -> bool {
        let queue = lock(&self.0);
        queue.as_ref().is_some_and(|q| !q.waiting.is_empty())
    }

    /// Take back a message the turn has not taken yet.
    fn withdraw(&self, id: u64) -> bool {
        lock(&self.0).as_mut().is_some_and(|queue| {
            let before = queue.waiting.len();
            queue.waiting.retain(|m| m.id != id);
            queue.waiting.len() < before
        })
    }

    fn close(&self, reason: acp::StopReason, left: Fate) {
        let Some(queue) = lock(&self.0).take() else {
            return;
        };
        for sender in queue.taken {
            let _ = sender.send(Fate::Absorbed(reason));
        }
        for message in queue.waiting {
            let _ = message.sender.send(left);
        }
    }
}

/// A turn that takes steering messages.
pub(super) struct Turn<'a>(&'a Steers);

impl Turn<'_> {
    /// Answer every message, now that the turn ended with `reason`.
    pub(super) fn end(self, reason: acp::StopReason) {
        let left = match reason {
            acp::StopReason::Cancelled => Fate::Dropped,
            _ => Fate::Missed,
        };
        self.0.close(reason, left);
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.close(acp::StopReason::EndTurn, Fate::Missed);
    }
}

/// Whether a prompt asks to steer the running turn.
pub(super) fn requested(req: &acp::PromptRequest) -> bool {
    let nyq = req.meta.as_ref().and_then(|m| m.get("nyq"));
    nyq.is_some_and(|n| n["steer"] == true)
}

/// Hand a steering prompt to the running turn and wait for its fate.
/// `command` says whether a leading slash command would run in nyq.
pub(super) async fn steer(
    steers: &Steers,
    blocks: &[acp::ContentBlock],
    command: impl Fn(&str) -> bool,
    cancelled: impl Future<Output = ()>,
) -> Result<acp::PromptResponse, sdk::Error> {
    let invalid = |why: &str| sdk::Error::invalid_params().data(why.to_string());
    let mut text = String::new();
    for block in blocks {
        match block {
            acp::ContentBlock::Text(t) => text.push_str(&t.text),
            _ => return Err(invalid("a steering message takes text only")),
        }
    }
    if text.trim().is_empty() {
        return Err(invalid("the steering message is empty"));
    }
    if text.len() > MAX_BYTES {
        return Err(invalid("a steering message may have at most 64 KiB"));
    }
    if command(&text) {
        return Err(invalid("a command cannot steer a running turn"));
    }
    let missed = || {
        sdk::Error::invalid_request()
            .data("no turn is running that can take this message; send it as a new prompt")
    };
    let (id, mut fate) = steers.send(text).ok_or_else(missed)?;
    let fate = tokio::select! {
        biased;
        fate = &mut fate => fate,
        _ = cancelled => {
            if steers.withdraw(id) {
                Ok(Fate::Dropped)
            } else {
                fate.await
            }
        }
    };
    let (reason, steering) = match fate {
        Ok(Fate::Absorbed(reason)) => (reason, "absorbed"),
        Ok(Fate::Dropped) => (acp::StopReason::Cancelled, "dropped"),
        Ok(Fate::Missed) | Err(_) => return Err(missed()),
    };
    Ok(
        acp::PromptResponse::new(reason)
            .meta(nyq_meta(serde_json::json!({ "steering": steering }))),
    )
}
