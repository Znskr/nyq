//! Which images a request carries. The transcript keeps every image; a
//! request leaves out those a provider would refuse and, when they add up to
//! too much, the oldest. Each one left out becomes a note that says where the
//! saved copy is, so the model can still open it.

use std::borrow::Cow;

use super::Agent;
use crate::tools::image::{self, MAX_SEND_SIDE};
use crate::types::{Image, Item};

/// Pixels per side when a request carries more than [`MANY`] images.
const MANY_SIDE: u32 = 2_000;
const MANY: usize = 20;

/// What the images of one request may add up to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Limit {
    /// Encoded (base64) bytes, as they travel in the request.
    pub(super) bytes: usize,
    pub(super) count: usize,
}

impl Default for Limit {
    fn default() -> Self {
        Limit {
            bytes: 30 * 1024 * 1024,
            count: 100,
        }
    }
}

/// How many images `items` carry and their encoded size.
pub(super) fn carried(items: &[Item]) -> Limit {
    let mut sum = Limit { bytes: 0, count: 0 };
    for item in items {
        if let Item::User { images, .. } = item {
            sum.count += images.len();
            sum.bytes += images.iter().map(|i| i.data.len()).sum::<usize>();
        }
    }
    sum
}

/// Whether the provider refused a request for its size in bytes or its
/// number of images, rather than for its length in tokens.
pub(super) fn is_size_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let Some(e) = cause.downcast_ref::<crate::provider::sse::HttpError>() else {
            return false;
        };
        let text = e.message.to_ascii_lowercase();
        e.status == 413
            || (e.status == 400
                && ["request_too_large", "payload too large", "too many images"]
                    .iter()
                    .any(|sign| text.contains(sign)))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Fate {
    Send,
    /// Too large for any request.
    Large,
    /// Too large next to so many others.
    LargeForMany,
    /// Among the oldest of too many.
    Old,
}

/// Decide for each image, oldest first. The oldest go in blocks of a quarter
/// of the limit, counted from the start, so the request's prefix (and the
/// provider's cache of it) changes once per block and not with every image.
fn fates(images: &[&Image], limit: Limit) -> Vec<Fate> {
    let mut out: Vec<Fate> = images
        .iter()
        .map(|i| match image::too_large(i) {
            Some(_) => Fate::Large,
            None => Fate::Send,
        })
        .collect();
    let sent: Vec<usize> = (0..images.len())
        .filter(|&i| out[i] == Fate::Send)
        .collect();
    let mut bytes: usize = sent.iter().map(|&i| images[i].data.len()).sum();
    let mut count = sent.len();
    let mut next = sent.iter().copied().peekable();
    while bytes > limit.bytes || count > limit.count {
        let mut block = Limit { bytes: 0, count: 0 };
        while let Some(&i) = next.peek() {
            let len = images[i].data.len();
            if block.count > 0
                && (block.count >= limit.count / 4 || block.bytes + len > limit.bytes / 4)
            {
                break;
            }
            block.count += 1;
            block.bytes += len;
            out[i] = Fate::Old;
            next.next();
        }
        bytes -= block.bytes;
        count -= block.count;
    }
    if count > MANY {
        for (fate, image) in out.iter_mut().zip(images) {
            let wide = crate::usage::tokens::image_size(&image.data)
                .is_some_and(|(w, h)| w.max(h) > MANY_SIDE);
            if *fate == Fate::Send && wide {
                *fate = Fate::LargeForMany;
            }
        }
    }
    out
}

fn note(image: &Image, fate: Fate, saved: Option<&str>) -> String {
    let what = image::describe(image);
    let place = saved.map_or(String::new(), |p| format!(" It is saved at {p}."));
    match fate {
        Fate::Old => format!(
            "[An older image ({what}) was left out to keep the request within its size limit.{}]",
            saved.map_or(String::new(), |p| format!(
                " It is saved at {p}; open that file to see it again."
            ))
        ),
        _ => {
            let side = if fate == Fate::LargeForMany {
                MANY_SIDE
            } else {
                MAX_SEND_SIDE
            };
            format!(
                "[An image ({what}) was not sent: the limit is 3.75 MiB and {side} pixels per side{}.{place} \
                 To see it, make a smaller copy with an image tool and open that.]",
                if fate == Fate::LargeForMany {
                    " in a request with this many images"
                } else {
                    ""
                }
            )
        }
    }
}

/// `items` with the images one request may carry. `save` returns where the
/// session keeps an image.
pub(super) fn fit<'a>(
    items: Cow<'a, [Item]>,
    limit: Limit,
    save: &dyn Fn(&Image) -> Option<String>,
) -> Cow<'a, [Item]> {
    let all: Vec<&Image> = items
        .iter()
        .filter_map(|i| match i {
            Item::User { images, .. } => Some(images),
            _ => None,
        })
        .flatten()
        .collect();
    if all.is_empty() {
        return items;
    }
    let mut fates = fates(&all, limit).into_iter();
    let mut out = items.into_owned();
    for item in &mut out {
        let Item::User { text, images, .. } = item else {
            continue;
        };
        // The model asked for a tool's image and knows where it is from.
        let from_tool = super::carry::is_tool_images(text);
        let mut paths = Vec::new();
        let mut notes = Vec::new();
        images.retain(|image| {
            let fate = fates.next().unwrap_or(Fate::Send);
            if fate != Fate::Send {
                notes.push(note(image, fate, save(image).as_deref()));
            } else if !from_tool {
                paths.extend(save(image));
            }
            fate == Fate::Send
        });
        if !paths.is_empty() {
            notes.insert(0, format!("[Attached, and saved at: {}]", paths.join(", ")));
        }
        for note in notes {
            text.push_str("\n\n");
            text.push_str(&note);
        }
    }
    Cow::Owned(out)
}

impl Agent {
    /// Save an image with the session (once) and return its path. None
    /// without a profile to save in.
    pub(super) fn save_image(&self, image: &Image) -> Option<String> {
        let home = self
            .permissions
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())?;
        let session = self
            .session
            .as_ref()
            .map(|s| s.id.as_str())
            .or(self.usage_session_id.as_deref());
        let key = crate::tools::artifacts::session_key(session);
        image::store(home, &key, image).map(|p| crate::tools::slash_path(&p))
    }

    fn image_model(&self) -> String {
        format!("{}/{}", self.provider.name(), self.provider.model())
    }

    /// `items` with the images a request to the current model may carry.
    pub(super) fn fit_images<'a>(&self, items: Cow<'a, [Item]>) -> Cow<'a, [Item]> {
        let limit = self
            .compaction
            .image_limits
            .get(&self.image_model())
            .copied()
            .unwrap_or_default();
        fit(items, limit, &|image| self.save_image(image))
    }

    /// The transcript as a request carries it: pruned, with the images that fit.
    pub(super) fn request_items(&self) -> Cow<'_, [Item]> {
        self.fit_images(self.projected())
    }

    /// After the provider refused a request that carried `sent` for its size:
    /// send this model fewer images from now on. False when it had none.
    pub(super) fn fewer_images(&mut self, sent: Limit) -> bool {
        if sent.count == 0 {
            return false;
        }
        let limit = Limit {
            bytes: sent.bytes * 3 / 4,
            count: sent.count * 3 / 4,
        };
        crate::trace::log("provider", || format!("images limited to {limit:?}"));
        self.compaction
            .image_limits
            .insert(self.image_model(), limit);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use base64::Engine;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent::test_support::*;
    use crate::provider::{EventSink, Provider};
    use crate::types::{Request, Response};

    /// A PNG header for `w`×`h`, padded to `bytes`.
    fn png(w: u32, h: u32, bytes: usize) -> Image {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(w.to_be_bytes());
        data.extend(h.to_be_bytes());
        data.resize(bytes.max(33), 0);
        Image {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(data),
        }
    }

    fn shown(images: Vec<Image>) -> Item {
        Item::User {
            text: "look".into(),
            images,
            labels: Vec::new(),
        }
    }

    fn fitted(items: &[Item], limit: Limit) -> Vec<Item> {
        fit(Cow::Borrowed(items), limit, &|_| Some("/saved.png".into())).into_owned()
    }

    #[test]
    fn oversized_images_become_notes_with_the_saved_path() {
        const MIB: usize = 1024 * 1024;
        let small = png(800, 600, 100);
        let items = [shown(vec![
            png(100, 100, 4 * MIB),
            png(8_001, 10, 100),
            small.clone(),
        ])];
        let out = fitted(&items, Limit::default());
        let Item::User { text, images, .. } = &out[0] else {
            panic!()
        };
        assert_eq!(images, &[small]);
        assert_eq!(text.matches("was not sent").count(), 2, "{text}");
        assert!(text.contains("image/png, 100×100, 4.0 MiB"), "{text}");
        assert!(text.contains("saved at /saved.png. To see it"), "{text}");
        assert!(text.contains("[Attached, and saved at: /saved.png]"));

        // 2,000 pixels per side once more than 20 images travel together.
        let wide = |n| vec![shown(vec![png(2_001, 10, 100); n])];
        assert_eq!(carried(&fitted(&wide(20), Limit::default())).count, 20);
        let out = fitted(&wide(21), Limit::default());
        assert_eq!(carried(&out).count, 0);
        assert!(matches!(&out[0], Item::User { text, .. } if text.contains("2000 pixels")));
    }

    #[test]
    fn the_oldest_images_go_in_blocks() {
        let items =
            |n: u32| -> Vec<Item> { (0..n).map(|i| shown(vec![png(i + 1, 1, 100)])).collect() };
        let kept = |n| {
            let out = fitted(&items(n), Limit::default());
            let first = out
                .iter()
                .position(|i| matches!(i, Item::User { images, .. } if !images.is_empty()));
            (first, carried(&out).count)
        };
        assert_eq!(kept(100), (Some(0), 100));
        assert_eq!(kept(101), (Some(25), 76));
        assert_eq!(kept(125), (Some(25), 100));
        assert_eq!(kept(126), (Some(50), 76));
        // The prefix is the same until the next block goes.
        let (a, b) = (
            fitted(&items(101), Limit::default()),
            fitted(&items(125), Limit::default()),
        );
        assert_eq!(a[..], b[..101]);

        // By size: blocks of a quarter of the limit.
        let sized: Vec<Item> = (0..9).map(|_| shown(vec![png(1, 1, 750)])).collect();
        let limit = Limit {
            bytes: 8_000,
            count: 100,
        };
        assert_eq!(carried(&fitted(&sized, limit)).count, 7);
        // A limit of nothing leaves nothing, however large one image is.
        let none = Limit { bytes: 0, count: 0 };
        assert_eq!(carried(&fitted(&sized, none)).count, 0);
    }

    #[test]
    fn attachments_are_saved_with_the_session_and_reopened() {
        let home = tempfile::tempdir().unwrap();
        let mut agent = agent(Response::default(), None);
        agent.permissions = Arc::new(crate::permissions::Permissions {
            path: home.path().join("permissions.json"),
            ..Default::default()
        });
        let image = png(5, 5, 100);
        let stored = vec![
            shown(vec![image.clone()]),
            Item::User {
                text: "[1 image(s) returned by the tool calls above]".into(),
                images: vec![image.clone()],
                labels: Vec::new(),
            },
        ];
        agent.items = stored.clone();
        let first = agent.request_items().into_owned();
        assert_eq!(first, agent.request_items().into_owned());
        // The transcript itself stays as the user wrote it.
        assert_eq!(agent.items, stored);
        assert_eq!(first[1], stored[1]);
        let Item::User { text, images, .. } = &first[0] else {
            panic!()
        };
        assert_eq!(images.len(), 1);
        let path = text
            .split("saved at: ")
            .nth(1)
            .and_then(|p| p.strip_suffix(']'))
            .unwrap();
        assert!(std::path::Path::new(path).starts_with(home.path().join("artifacts")));
        assert_eq!(crate::tools::image::load(path.as_ref()).unwrap(), image);
    }

    /// Refuses requests with more than `max` images as too large.
    #[derive(Clone)]
    struct Picky {
        max: usize,
        seen: Arc<Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl Provider for Picky {
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "fake"
        }
        fn set_model(&mut self, _: String) {}
        fn fork(&self) -> Box<dyn Provider> {
            Box::new(self.clone())
        }
        async fn stream(&self, req: Request<'_>, _: EventSink<'_>) -> anyhow::Result<Response> {
            let n = carried(req.items).count;
            self.seen.lock().unwrap().push(n);
            if n > self.max {
                return Err(crate::provider::sse::HttpError {
                    status: 413,
                    retry_after: None,
                    plan_quota: false,
                    message: "HTTP 413 · request_too_large".into(),
                }
                .into());
            }
            Ok(reply(vec![Item::Assistant { text: "ok".into() }]))
        }
    }

    /// Counts what it is asked and refuses it.
    struct Refuse(Vec<String>);
    #[async_trait::async_trait]
    impl crate::agent::Ui for Refuse {
        fn stream(&mut self, _: &crate::types::StreamEvent) {}
        fn end_message(&mut self) {}
        fn tool_start(&mut self, _: &str, _: &str) {}
        fn tool_end(&mut self, _: &str, _: &crate::tools::ToolOutput) {}
        async fn approve(
            &mut self,
            req: &crate::agent::ApprovalRequest<'_>,
        ) -> crate::agent::Approval {
            self.0.push(req.tool.to_string());
            crate::agent::Approval::No
        }
    }

    #[tokio::test]
    async fn ask_mode_asks_before_images_go_to_another_model() {
        use crate::permissions::Mode;
        for (mode, asked) in [(Mode::Ask, 1), (Mode::Yolo, 0)] {
            let mut agent = scripted(vec![
                reply(vec![call("v", "vision", serde_json::json!({}))]),
                reply(vec![Item::Assistant { text: "ok".into() }]),
            ]);
            agent.permission_mode = mode;
            let (tool, _) = probe("vision", read_effects, false);
            agent.tools.add(Box::new(tool));
            let mut ui = Refuse(Vec::new());
            agent
                .turn(Item::user("go"), &mut ui, CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(ui.0.len(), asked, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_size_rejection_retries_with_fewer_images_and_remembers() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut agent = agent(Response::default(), None);
        agent.context_window = 0;
        agent.items = (0..8).map(|_| shown(vec![png(4, 4, 100)])).collect();
        agent.submitted = agent.items.len();
        agent.provider = Box::new(Picky {
            max: 5,
            seen: seen.clone(),
        });
        for text in ["one", "two"] {
            agent
                .turn(Item::user(text), &mut QuietUi, CancellationToken::new())
                .await
                .unwrap();
        }
        // 8, then two retries; the next turn starts at the lower limit.
        assert_eq!(*seen.lock().unwrap(), [8, 6, 4, 4]);
        assert!(!agent
            .items
            .iter()
            .any(|i| matches!(i, Item::Compaction { .. })));
        agent.reset(None);
        assert!(agent.compaction.image_limits.is_empty());

        // Without images it is an overflow, and with nothing to compact, an error.
        let seen = Arc::new(Mutex::new(Vec::new()));
        agent.provider = Box::new(Picky {
            max: 0,
            seen: seen.clone(),
        });
        agent
            .turn(
                shown(vec![png(4, 4, 100)]),
                &mut QuietUi,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), [1, 0]);
    }
}
