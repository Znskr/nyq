//! Images: the `view_image` tool and `@path` attachments in user messages.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};

use super::{Registry, Tool, ToolCtx, ToolOutput};
use crate::types::{Image, Item, ToolSpec};

const MAX_BYTES: u64 = 20 * 1024 * 1024;
const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

pub fn register(r: &mut Registry) {
    r.add(Box::new(ViewImage));
    r.add(Box::new(Vision));
}

pub(crate) const VISION: &str = "vision";

/// Whether the catalog says `model` cannot read images (unknown models are
/// assumed to; on DeepSeek, only models nyq knows as vision-capable can).
/// Looked up once per model.
pub(crate) fn text_only(provider: &str, model: &str) -> bool {
    static SEEN: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(String, String), bool>>,
    > = std::sync::LazyLock::new(Default::default);
    let key = (provider.to_string(), model.to_string());
    if let Some(known) = SEEN.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return *known;
    }
    let meta = crate::catalog::lookup(&crate::config::home(), provider, model);
    let text_only = match meta.and_then(|meta| meta.image_input) {
        Some(image) => !image,
        None => provider == "deepseek" && !crate::provider::deepseek::vision_capable(model),
    };
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, text_only);
    text_only
}

/// Whether `provider`'s current model reads images: what its saved
/// connection says, else the catalog.
pub(crate) fn reads_images(provider: &dyn crate::provider::Provider) -> bool {
    match provider.connection().and_then(|c| c.image_input) {
        Some(reads) => reads,
        None => !text_only(provider.pricing_provider(), provider.model()),
    }
}

/// The largest image a request carries, before encoding, and its longest side.
const MAX_SEND: usize = 15 * 1024 * 1024 / 4;
pub(crate) const MAX_SEND_SIDE: u32 = 8_000;

fn byte_len(image: &Image) -> usize {
    let data = image.data.trim_end_matches('=');
    data.len() * 3 / 4
}

/// Type, dimensions and size, e.g. `image/png, 800×600, 1.2 MiB`.
pub(crate) fn describe(image: &Image) -> String {
    let size = crate::usage::tokens::image_size(&image.data)
        .map(|(w, h)| format!(", {w}×{h}"))
        .unwrap_or_default();
    let bytes = match byte_len(image) {
        n if n < 1024 * 1024 => format!("{} KiB", n.div_ceil(1024)),
        n => format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0)),
    };
    format!("{}{size}, {bytes}", image.media_type)
}

/// Why no request can carry this image, if it is too large.
pub(crate) fn too_large(image: &Image) -> Option<String> {
    let wide = crate::usage::tokens::image_size(&image.data)
        .is_some_and(|(w, h)| w.max(h) > MAX_SEND_SIDE);
    (byte_len(image) > MAX_SEND || wide).then(|| {
        format!(
            "it is too large to look at ({}; the limit is 3.75 MiB and {MAX_SEND_SIDE} pixels per side). \
             Make a smaller copy with an image tool and open that.",
            describe(image)
        )
    })
}

/// Where a session's images are kept.
fn attachments(home: &Path, session_key: &str) -> PathBuf {
    home.join("artifacts").join(session_key).join("images")
}

/// Keep an image with the session, named by its content, and return the path.
pub(crate) fn store(home: &Path, session_key: &str, image: &Image) -> Option<PathBuf> {
    use sha2::Digest;
    let digest: String = sha2::Sha256::digest(image.data.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let ext = match image.media_type.as_str() {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    let path = attachments(home, session_key).join(format!("{digest}.{ext}"));
    if path.is_file() {
        return Some(path);
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .ok()?;
    crate::session::write_private(&path, &bytes).ok()?;
    Some(path)
}

/// Whether `path` is an image nyq saved with a session. Those may be read
/// although they are inside nyq's own directory.
pub(crate) fn is_saved(path: &Path) -> bool {
    let (Ok(root), Ok(path)) = (
        crate::winpath::canonicalize(crate::config::home().join("artifacts")),
        crate::winpath::canonicalize(path),
    ) else {
        return false;
    };
    path.strip_prefix(root).is_ok_and(|rest| {
        let parts: Vec<_> = rest.components().collect();
        parts.len() == 3 && parts[1].as_os_str() == "images"
    })
}

/// Store images for a text-only model and say how to look at them.
pub(crate) fn park_images(home: &Path, session_key: &str, images: &[Image]) -> String {
    let paths: Vec<String> = images
        .iter()
        .filter_map(|image| store(home, session_key, image))
        .map(|path| super::slash_path(&path))
        .collect();
    if paths.is_empty() {
        return "[Image(s) were attached, but the current model cannot read images and they could not be stored.]".into();
    }
    format!(
        "[Image(s) attached: {}. The current model cannot see images; call {VISION} with these paths and a question to learn what they show.]",
        paths.join(", ")
    )
}

const VISION_SYSTEM: &str = "\
You describe images for a coding agent that cannot see them. Answer the question precisely and \
factually: quote visible text verbatim (code, errors, labels), describe layout, state, colors and \
anything unusual that bears on the question. Say when something is unreadable; never guess.";

/// `vision`: show images to a vision-capable model of the same provider and
/// return its textual description. Offered only while the session model is
/// text-only.
struct Vision;

#[async_trait::async_trait]
impl Tool for Vision {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: VISION.into(),
            description: "Look at images (PNG, JPEG, GIF, WebP) through a vision-capable model, since the current \
                model cannot see them: screenshots, diagrams, attached images. Returns a textual description \
                focused on your question."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Image file paths (workspace files or attached-image paths)."},
                    "question": {"type": "string", "description": "What you need to know from the images."}
                },
                "required": ["paths", "question"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        let names: Vec<&str> = args["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .collect();
        let question = args["question"].as_str().unwrap_or("");
        format!("{}: {question}", names.join(", "))
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        args["paths"].as_array().is_some_and(|paths| {
            paths.iter().filter_map(Value::as_str).any(|raw| {
                let path = resolve(cwd, raw);
                !is_saved(&path) && !crate::agent::inside(cwd, &path.to_string_lossy())
            })
        })
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::reads_only()
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let paths: Vec<&str> = args["paths"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let Some(question) = args["question"].as_str().filter(|q| !q.trim().is_empty()) else {
            return ToolOutput::err("vision: missing `question`");
        };
        if paths.is_empty() {
            return ToolOutput::err("vision: give at least one image path in `paths`");
        }
        let mut images = Vec::new();
        for raw in &paths {
            let path = resolve(&ctx.cwd, raw);
            if let Some(msg) = super::SecretRoots::load().reject(raw, &path) {
                return ToolOutput::err(format!("vision: {msg}"));
            }
            match load(&path) {
                Ok(image) => match too_large(&image) {
                    Some(why) => return ToolOutput::err(format!("vision: {raw}: {why}")),
                    None => images.push(image),
                },
                Err(e) => return ToolOutput::err(format!("vision: {e:#}")),
            }
        }
        let Some(parent) = &ctx.provider else {
            return ToolOutput::err("vision: no model provider in this context");
        };
        let own = parent.connection().and_then(|c| c.vision_model);
        let Some(model) = own.or_else(|| {
            crate::catalog::vision_model(
                &crate::config::home(),
                parent.pricing_provider(),
                parent.model(),
            )
        }) else {
            return ToolOutput::err(
                "vision: no vision-capable model is known for this provider. Set NYQ_VISION_MODEL to one, or ask the user to describe the image.",
            );
        };
        let mut provider = parent.fork();
        provider.set_model(model.clone());
        provider.set_effort(None);
        let items = [Item::User {
            text: question.to_string(),
            images,
            labels: Vec::new(),
        }];
        let req = crate::types::Request {
            system: VISION_SYSTEM,
            items: &items,
            tools: &[],
        };
        let mut ignore = |_: crate::types::StreamEvent| {};
        let response = tokio::select! {
            r = provider.stream(req, &mut ignore) => r,
            _ = ctx.cancel.cancelled() => return ToolOutput::err("Cancelled by user."),
        };
        match response {
            Ok(response) => {
                let text: String = response
                    .items
                    .iter()
                    .filter_map(|i| match i {
                        Item::Assistant { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                if text.trim().is_empty() {
                    return ToolOutput::err(format!("vision: {model} returned no description"));
                }
                ToolOutput::ok(format!("[{model} describes the image(s)]\n{}", text.trim()))
            }
            Err(e) => ToolOutput::err(format!("vision: {model}: {e:#}")),
        }
    }
}

/// Media type from the file's magic bytes.
pub(crate) fn media_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// Decode image bytes, requiring the claimed MIME type to match the magic bytes.
pub(crate) fn image_from_bytes(bytes: &[u8], claimed: &str) -> Result<Image> {
    if bytes.len() as u64 > MAX_BYTES {
        bail!("image exceeds 20 MB");
    }
    let Some(detected) = media_type(bytes) else {
        bail!("not a PNG, JPEG, GIF or WebP image");
    };
    let claimed = claimed.split(';').next().unwrap_or(claimed).trim();
    if !claimed.eq_ignore_ascii_case(detected) {
        bail!("mime type {claimed} does not match the image bytes ({detected})");
    }
    Ok(Image {
        media_type: detected.into(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

pub fn load(path: &Path) -> Result<Image> {
    let bytes = super::safeio::read_capped(path, MAX_BYTES)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!(
            "{} is {} MB; images are limited to 20 MB",
            path.display(),
            (bytes.len() as u64) / (1024 * 1024)
        );
    }
    let Some(media_type) = media_type(&bytes) else {
        bail!("{} is not a PNG, JPEG, GIF or WebP image", path.display());
    };
    Ok(Image {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
    })
}

/// `read_file` on an image: show it to a model that reads images, and point
/// any other model at `vision`.
pub(crate) fn read_file(reader: impl std::io::Read, raw: &str, ctx: &ToolCtx) -> ToolOutput {
    use std::io::Read;
    if ctx
        .provider
        .as_ref()
        .is_some_and(|p| !reads_images(p.as_ref()))
    {
        return ToolOutput::err(format!(
            "read_file: {raw} is an image, and the current model cannot see images. Call {VISION} with this path \
             and a question to learn what it shows."
        ));
    }
    let mut bytes = Vec::new();
    if let Err(e) = reader.take(MAX_BYTES + 1).read_to_end(&mut bytes) {
        return ToolOutput::err(format!("read_file: {e}: {raw}"));
    }
    let Some(media_type) = media_type(&bytes) else {
        return ToolOutput::err(format!("read_file: {raw} is a binary file."));
    };
    let image = Image {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
    };
    match too_large(&image) {
        Some(why) => ToolOutput::err(format!("read_file: {raw}: {why}")),
        None => ToolOutput {
            content: format!("{raw} is an image ({}); it follows.", describe(&image)),
            images: vec![image],
            ..ToolOutput::default()
        },
    }
}

/// Undo a `file://` URL's percent-encoding.
fn percent_decode(raw: &str) -> String {
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
            }
            (b, ..) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

fn resolve(cwd: &Path, raw: &str) -> PathBuf {
    if let Some(url) = raw.strip_prefix("file://") {
        // As written first: nyq also accepts a plain path after `file://`.
        let plain = cwd.join(url);
        return if plain.exists() {
            plain
        } else {
            cwd.join(percent_decode(url))
        };
    }
    let expanded = match raw.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => PathBuf::from(raw),
    };
    cwd.join(expanded)
}

/// `text` split into words the way terminals write a dropped path: a word in
/// quotes and a backslash before a space keep the path together. Quotes count
/// only around a whole word, so prose with apostrophes splits as usual. Each
/// word comes with whether an `@` was in front.
fn words(text: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let explicit = rest.starts_with('@');
        let body = rest.trim_start_matches('@');
        let quoted = body
            .chars()
            .next()
            .filter(|q| matches!(q, '\'' | '"'))
            .and_then(|q| {
                let (word, after) = body[1..].split_once(q)?;
                let ends = after
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c.is_ascii_punctuation());
                ends.then_some((word.to_string(), after))
            });
        let (word, after) = quoted.unwrap_or_else(|| {
            let mut word = String::new();
            let mut chars = body.char_indices().peekable();
            let mut end = body.len();
            while let Some((i, c)) = chars.next() {
                if c.is_whitespace() {
                    end = i;
                    break;
                }
                match chars.peek() {
                    // Windows separates directories with a backslash.
                    Some(&(_, next)) if c == '\\' && !(cfg!(windows) && next.is_alphanumeric()) => {
                        word.push(next);
                        chars.next();
                    }
                    _ => word.push(c),
                }
            }
            (word, &body[end..])
        });
        out.push((explicit, word));
        rest = after.trim_start();
    }
    out
}

fn has_image_extension(raw: &str) -> bool {
    Path::new(raw)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// The images a paste consists of when it is nothing but absolute paths to
/// image files, as terminals paste files dragged into them; else None.
pub(crate) fn dropped(pasted: &str) -> Option<Vec<(Image, String)>> {
    if pasted.len() > 16 * 1024 {
        return None;
    }
    let words = words(pasted);
    let images: Option<Vec<_>> = words
        .iter()
        .map(|(explicit, raw)| {
            let path = resolve(Path::new(""), raw);
            if *explicit || !path.is_absolute() || !has_image_extension(raw) || !path.is_file() {
                return None;
            }
            let label = path.file_name()?.to_string_lossy().into_owned();
            Some((load(&path).ok()?, label))
        })
        .collect();
    images.filter(|images| !images.is_empty())
}

/// Whether `text` names an image file: `@path`, or a bare path that exists.
pub fn names_image(text: &str, cwd: &Path) -> bool {
    words(text).iter().any(|(explicit, word)| {
        let raw = word.trim_matches(|c| c == '\'' || c == '"');
        has_image_extension(raw) && (*explicit || resolve(cwd, raw).is_file())
    })
}

/// Build a user message, attaching images referenced as `@path` or as a bare
/// path to an existing image file (as terminals paste on drag-and-drop).
/// Returns the message and the attached paths, or an error for an `@path`
/// image that can't be loaded.
pub fn user_message(text: &str, cwd: &Path) -> Result<(Item, Vec<String>)> {
    let mut images = Vec::new();
    let mut attached = Vec::new();
    for (explicit, word) in words(text) {
        let raw = word.trim_matches(|c| c == '\'' || c == '"');
        if !has_image_extension(raw) || attached.iter().any(|a| a == raw) {
            continue;
        }
        let path = resolve(cwd, raw);
        if !explicit && !path.is_file() {
            continue;
        }
        images.push(load(&path)?);
        attached.push(raw.to_string());
    }
    Ok((
        Item::User {
            text: text.to_string(),
            images,
            labels: Vec::new(),
        },
        attached,
    ))
}

/// Like [`user_message`], but a failed `@image` keeps the text. The third
/// value is the load error, so the caller can warn and still send the message.
pub fn user_turn(text: &str, cwd: &Path) -> (Item, Vec<String>, Option<String>) {
    match user_message(text, cwd) {
        Ok((item, attached)) => (item, attached, None),
        Err(e) => (Item::user(text), Vec::new(), Some(format!("{e:#}"))),
    }
}

struct ViewImage;

#[async_trait::async_trait]
impl Tool for ViewImage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "view_image".into(),
            description: "Look at an image file (PNG, JPEG, GIF, WebP) from the workspace, e.g. a screenshot or diagram.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string", "description": "Image file path"}},
                "required": ["path"]
            }),
        }
    }

    fn summary(&self, args: &Value) -> String {
        args["path"].as_str().unwrap_or("").to_string()
    }

    fn needs_approval_for(&self, args: &Value, cwd: &Path) -> bool {
        args["path"].as_str().is_some_and(|raw| {
            let path = resolve(cwd, raw);
            !is_saved(&path) && !crate::agent::inside(cwd, &path.to_string_lossy())
        }) || super::likely_secret_path_arg(args, cwd)
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::reads_only()
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(raw) = args["path"].as_str() else {
            return ToolOutput::err("view_image: missing `path`");
        };
        let path = resolve(&ctx.cwd, raw);
        if let Some(msg) = super::SecretRoots::load().reject(raw, &path) {
            return ToolOutput::err(format!("view_image: {msg}"));
        }
        match load(&path) {
            Ok(image) => match too_large(&image) {
                Some(why) => ToolOutput::err(format!("view_image: {raw}: {why}")),
                None => ToolOutput {
                    images: vec![image],
                    ..ToolOutput::ok(format!("Loaded {raw}; the image follows."))
                },
            },
            Err(e) => ToolOutput::err(format!("view_image: {e:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_uses_expanded_image_path() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!ViewImage.needs_approval_for(&json!({"path": "shot.png"}), dir.path()));
        assert!(ViewImage.needs_approval_for(&json!({"path": "~/Pictures/shot.png"}), dir.path()));
        let other = tempfile::tempdir().unwrap();
        let raw = format!("file://{}", other.path().join("shot.png").display());
        assert!(ViewImage.needs_approval_for(&json!({"path": raw}), dir.path()));
    }

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];

    #[test]
    fn attaches_explicit_and_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), PNG).unwrap();
        let (item, attached) = user_message(
            "what is in @shot.png and shot.png? not missing.png",
            dir.path(),
        )
        .unwrap();
        assert_eq!(attached, vec!["shot.png"]);
        let Item::User { images, text, .. } = item else {
            panic!()
        };
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert!(text.contains("@shot.png"));
        assert!(images[0]
            .data_url()
            .starts_with("data:image/png;base64,iVBOR"));
        let (_, attached, warning) = user_turn("see @shot.png", dir.path());
        assert!(warning.is_none() && attached == vec!["shot.png"]);
    }

    #[test]
    fn explicit_missing_or_non_image_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(user_message("see @nope.png", dir.path()).is_err());
        std::fs::write(dir.path().join("fake.jpg"), b"text").unwrap();
        assert!(user_message("see @fake.jpg", dir.path()).is_err());
        assert!(user_message("plain text only", dir.path())
            .unwrap()
            .1
            .is_empty());
        let (item, attached, warning) = user_turn("long note @nope.png", dir.path());
        let Item::User { text, images, .. } = item else {
            panic!()
        };
        assert_eq!(text, "long note @nope.png");
        assert!(images.is_empty() && attached.is_empty());
        assert!(warning.unwrap().contains("nope.png"));
        #[cfg(unix)]
        if Path::new("/dev/zero").exists() {
            let err = load(Path::new("/dev/zero")).unwrap_err();
            assert!(format!("{err:#}").contains("regular"), "{err:#}");
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // Serializes env-var mutation.
    async fn vision_asks_a_vision_model_and_parks_images() {
        use crate::provider::{EventSink, Provider};
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Seen(Arc<Mutex<Vec<(String, usize)>>>, Arc<Mutex<String>>);
        #[async_trait::async_trait]
        impl Provider for Seen {
            fn name(&self) -> &str {
                "fake"
            }
            fn model(&self) -> &str {
                "text-model"
            }
            fn set_model(&mut self, m: String) {
                *self.1.lock().unwrap() = m;
            }
            fn fork(&self) -> Box<dyn Provider> {
                Box::new(self.clone())
            }
            async fn stream(
                &self,
                req: crate::types::Request<'_>,
                _: EventSink<'_>,
            ) -> anyhow::Result<crate::types::Response> {
                let Item::User { text, images, .. } = &req.items[0] else {
                    panic!()
                };
                self.0.lock().unwrap().push((text.clone(), images.len()));
                Ok(crate::types::Response {
                    items: vec![Item::Assistant {
                        text: "A red error banner reading \"boom\".".into(),
                    }],
                    ..Default::default()
                })
            }
        }
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old = std::env::var_os("NYQ_VISION_MODEL");
        std::env::set_var("NYQ_VISION_MODEL", "seeing-model");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.png"), PNG).unwrap();
        let seen = Seen::default();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            provider: Some(Arc::new(seen.clone())),
            ..Default::default()
        };
        let out = Vision
            .run(
                json!({"paths": ["a.png"], "question": "What does it say?"}),
                &ctx,
            )
            .await;
        match old {
            Some(v) => std::env::set_var("NYQ_VISION_MODEL", v),
            None => std::env::remove_var("NYQ_VISION_MODEL"),
        }
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("seeing-model") && out.content.contains("boom"),
            "{}",
            out.content
        );
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![("What does it say?".to_string(), 1)]
        );
        assert_eq!(*seen.1.lock().unwrap(), "seeing-model");
        assert!(!Vision.needs_approval_for(&json!({"paths": ["a.png"]}), dir.path()));
        assert!(Vision.needs_approval_for(&json!({"paths": ["/etc/x.png"]}), dir.path()));

        let home = tempfile::tempdir().unwrap();
        let image = load(&dir.path().join("a.png")).unwrap();
        let note = park_images(home.path(), "s1", &[image]);
        let path = note
            .split("attached: ")
            .nth(1)
            .unwrap()
            .split(". The")
            .next()
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), PNG);
        assert!(note.contains("call vision"), "{note}");
    }

    #[test]
    fn paths_with_spaces_are_attached_and_dropped_files_recognized() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("My Shot 1.png");
        std::fs::write(&shot, PNG).unwrap();
        std::fs::write(dir.path().join("b.png"), PNG).unwrap();
        let count = |text: &str| user_message(text, dir.path()).unwrap().1.len();
        assert_eq!(count("don't miss @\"My Shot 1.png\", it's 'b.png'"), 2);
        #[cfg(not(windows))]
        assert_eq!(count(r"what is in My\ Shot\ 1.png?"), 0);
        #[cfg(not(windows))]
        assert_eq!(count(r"what is My\ Shot\ 1.png"), 1);
        assert_eq!(count("the user's dog isn't in 'here"), 0);

        let full = shot.display().to_string();
        let b = dir.path().join("b.png").display().to_string();
        let names = |pasted: &str| -> Option<Vec<String>> {
            dropped(pasted).map(|d| d.into_iter().map(|(_, name)| name).collect())
        };
        let one = Some(vec!["My Shot 1.png".to_string()]);
        assert_eq!(names(&format!("'{full}'")), one);
        #[cfg(not(windows))]
        {
            assert_eq!(names(&format!("{} ", full.replace(' ', "\\ "))), one);
            assert_eq!(
                names(&format!("file://{}\n", full.replace(' ', "%20"))),
                one
            );
            assert_eq!(names(&format!("'{full}' {b}")).unwrap().len(), 2);
        }
        // Anything else is text: prose around a path, a relative or missing one.
        assert_eq!(names(&format!("look at {b}")), None);
        assert_eq!(names("b.png"), None);
        assert_eq!(names("/nonexistent/x.png"), None);
        assert_eq!(names(""), None);
    }

    /// The header of a `side`×1 PNG.
    fn wide(side: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(side.to_be_bytes());
        bytes.extend(1u32.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]);
        bytes
    }

    #[tokio::test]
    async fn read_file_shows_images_up_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            ..Default::default()
        };
        std::fs::write(dir.path().join("ok.png"), wide(8_000)).unwrap();
        std::fs::write(dir.path().join("wide.png"), wide(8_001)).unwrap();
        std::fs::write(dir.path().join("notes.txt"), "GIF89a is a format\n").unwrap();
        let mut tools = Registry::builtin();
        tools.refresh();
        let read = tools.get("read_file").unwrap();
        let out = read.run(json!({"path": "ok.png"}), &ctx).await;
        assert!(!out.is_error && out.images.len() == 1, "{}", out.content);
        assert!(out.content.contains("8000×1"), "{}", out.content);
        for tool in ["read_file", "view_image"] {
            let tool = tools.get(tool).unwrap();
            let out = tool.run(json!({"path": "wide.png"}), &ctx).await;
            assert!(out.is_error && out.images.is_empty());
            assert!(out.content.contains("smaller copy"), "{}", out.content);
        }
        let out = read.run(json!({"path": "notes.txt"}), &ctx).await;
        assert!(out.content.contains("GIF89a is a format") && out.images.is_empty());
    }

    #[test]
    fn saved_images_may_be_opened_although_nyq_home_is_closed() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("NYQ_HOME");
        std::env::set_var("NYQ_HOME", home.path());
        let image = image_from_bytes(PNG, "image/png").unwrap();
        let path = store(home.path(), "s1", &image).unwrap();
        assert_eq!(store(home.path(), "s1", &image).unwrap(), path);
        let other = home.path().join("artifacts/s1/bash-1.txt");
        std::fs::write(&other, "text").unwrap();
        let work = tempfile::tempdir().unwrap();
        let roots = crate::tools::SecretRoots::load();
        let raw = path.display().to_string();
        let args = json!({"path": raw});
        let allowed = roots.reject(&raw, &path).is_none()
            && !ViewImage.needs_approval_for(&args, work.path())
            && !crate::tools::outside_path_arg(work.path(), &args);
        let closed = roots.reject("x", &other).is_some()
            && roots.reject("x", &home.path().join("auth.json")).is_some();
        match old_home {
            Some(v) => std::env::set_var("NYQ_HOME", v),
            None => std::env::remove_var("NYQ_HOME"),
        }
        assert!(allowed && closed);
    }

    #[tokio::test]
    async fn view_image_returns_image() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.png"), PNG).unwrap();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            ..Default::default()
        };
        let out = ViewImage.run(json!({"path": "a.png"}), &ctx).await;
        assert!(!out.is_error);
        assert_eq!(out.images.len(), 1);
        assert!(ViewImage.run(json!({"path": "b.png"}), &ctx).await.is_error);
    }

    #[test]
    fn view_image_refuses_credential_files() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("NYQ_HOME");
        std::env::set_var("NYQ_HOME", home.path());
        std::fs::write(home.path().join("shot.png"), PNG).unwrap();
        let ctx = ToolCtx {
            cwd: home.path().into(),
            ..Default::default()
        };
        let out = futures::executor::block_on(ViewImage.run(json!({"path": "shot.png"}), &ctx));
        assert!(
            out.is_error && out.content.contains("credential"),
            "{}",
            out.content
        );
        assert!(out.images.is_empty());
        if let Some(v) = old_home {
            std::env::set_var("NYQ_HOME", v);
        } else {
            std::env::remove_var("NYQ_HOME");
        }
    }
}
