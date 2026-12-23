//! Scrub credentials from tool output before the model or the session file
//! sees it. Only distinctive token shapes are replaced, so ordinary source
//! code (`let token = next();`) reads unchanged.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

const MASK: &str = "[redacted]";

/// A variable name counts as sensitive when a secret keyword fills a
/// `_`-separated segment: `DB_PASS`, `client_secret` and
/// `AWS_SECRET_ACCESS_KEY` match; `monkey` and `keyboard` do not (the
/// keyword is not a whole segment).
const NAME: &str = r"(?:[A-Za-z0-9]+_)*(?:API_?KEY|APIKEY|TOKEN|SECRET|PASSWORD|PASSWD|PASS|PRIVATE_?KEY|ACCESS_?KEY|SSH_?KEY|CLIENT_?SECRET|DSN|JWT|MNEMONIC|SEED(?:_?PHRASE)?|KEY)(?:_[A-Za-z0-9]+)*";

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let literals: [(&str, &str); 14] = [
        // PEM private key blocks.
        (
            r"-----BEGIN ([A-Z0-9 ]*)PRIVATE KEY-----[\s\S]*?(-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
            "-----BEGIN ${1}PRIVATE KEY-----\n[redacted]\n-----END ${1}PRIVATE KEY-----",
        ),
        // Credentials inside a URL (scheme://user:password@host/…) — any
        // scheme that carries userinfo, including `redis://:pass@`.
        (
            r#"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/?#"'`<>@]*:[^\s/?#"'`<>@]+@"#,
            "${1}[redacted]@",
        ),
        // JSON Web Tokens (three base64url segments, `{"` -> `eyJ`).
        (
            r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}",
            MASK,
        ),
        // OpenAI/Anthropic-style and Stripe keys.
        (r"\b(sk|rk)-[A-Za-z0-9_-]{20,}", MASK),
        (r"\b(sk|pk|rk)_(live|test)_[A-Za-z0-9]{10,}", MASK),
        // GitHub, GitLab and Slack tokens.
        (
            r"\b(gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,})",
            MASK,
        ),
        (r"\b(xox|xapp)[abprs]?-[A-Za-z0-9-]{10,}", MASK),
        // HuggingFace, npm, PyPI, Shopify, DigitalOcean, SendGrid keys.
        (
            r"\b(hf_[A-Za-z0-9]{20,}|npm_[A-Za-z0-9]{30,}|pypi-[A-Za-z0-9_-]{30,}|shpat_[A-Fa-f0-9]{30,}|dop_v1_[A-Fa-f0-9]{30,}|SG\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})",
            MASK,
        ),
        // AWS access key ids, and secret keys in config/env form.
        (r"\b(AKIA|ASIA)[0-9A-Z]{16}\b", MASK),
        (
            r"(?i)\b(aws_secret_access_key\s*[=:]\s*)[A-Za-z0-9/+]{40}\b",
            "${1}[redacted]",
        ),
        // Google API keys.
        (r"\bAIza[0-9A-Za-z_-]{35}\b", MASK),
        // Bearer tokens in headers and commands.
        (
            r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/-]{16,}=*",
            "${1}[redacted]",
        ),
        // `.netrc` (`machine m login u password p`) and `~/.pgpass`
        // (`host:port:db:user:pass`) credential lines.
        (
            r"(?im)^(\s*machine\s+\S+\s+login\s+\S+\s+password\s+)\S+",
            "${1}[redacted]",
        ),
        (
            r"(?m)^([^\s:]+:\d{1,5}:[^\s:]+:[^\s:]+:)[^\s:]{6,}\s*$",
            "${1}[redacted]",
        ),
    ];
    // `name=value` or `name: value` assignments (any case) whose name has
    // a secret segment — built with NAME interpolated.
    let named: [(String, &str); 3] = [
        // Unquoted at line start: the value must run to the line end, so
        // `password: String,` (a field type) stays readable.
        (
            format!(
                r#"(?im)^(\s*(?:\d+\t|[^\r\n]+?[:-]\d+[:-] )?\s*(?:export\s+)?{NAME}\s*[:=]\s*)[^\s#"',;{{}}\[\]()]{{6,}}(?:\s+#.*)?$"#
            ),
            "${1}[redacted]",
        ),
        // Quoted value (`"api_key": "x"`, `password = "x"`) anywhere on
        // a line.
        (
            format!(r#"(?i)\b(["']?{NAME}["']?\s*[:=]\s*["'])([^\n"']{{6,}})(["'])"#),
            "${1}[redacted]${3}",
        ),
        // And unquoted mid-line, e.g. inside a JSON string argument; the
        // value must end at a quote, whitespace, delimiter or line end —
        // never a comma, so `password: String,` still reads unchanged.
        (
            format!(
                r#"(?i)\b(["']?{NAME}["']?\s*[:=]\s*)([^\s"',;{{}}\[\]()]{{6,}})(["'\s;:)\]}}]|$)"#
            ),
            "${1}[redacted]${3}",
        ),
    ];
    literals
        .into_iter()
        .map(|(p, with)| (p.to_string(), with))
        .chain(named)
        .map(|(p, with)| (Regex::new(&p).expect("valid secret pattern"), with))
        .collect()
});

// ---------------------------------------------------------------- streaming

/// Largest single line held back while it is scrubbed. Longer lines are
/// omitted from streaming artifacts rather than risk splitting a secret across
/// a chunk boundary.
const STREAM_LINE_MAX: usize = 256 * 1024;
/// Begin markers shorter than this are still detected across overlong-line
/// chunks.
const PEM_SCAN_TAIL: usize = 128;

static PEM_BEGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN ([A-Z0-9 ]*)PRIVATE KEY-----").expect("valid PEM begin pattern")
});
static PEM_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").expect("valid PEM end pattern")
});

/// Scrub a byte stream incrementally. Complete lines are scrubbed with the
/// same patterns as complete text; private-key blocks are suppressed until
/// their end marker. Nothing is emitted for a partial line, so a token split
/// across reads cannot reach disk before it is recognized.
#[derive(Default)]
pub(crate) struct StreamScrub {
    pending: String,
    utf8_tail: Vec<u8>,
    pem: Option<String>,
    pem_scan_tail: String,
    overlong: bool,
}

impl StreamScrub {
    /// Scrub the next input bytes. The returned bytes are safe to persist;
    /// incomplete lines stay buffered until more input or [`Self::finish`].
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let text = self.decode(bytes, false);
        self.pending.push_str(&text);
        self.process(false)
    }

    /// Flush the end of the stream, closing an unterminated private-key block
    /// the same way scrubbing one complete string does.
    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let text = self.decode(&[], true);
        self.pending.push_str(&text);
        self.process(true)
    }

    /// Decode UTF-8 across read boundaries; malformed input becomes U+FFFD,
    /// matching the artifact reader's text-only purpose.
    fn decode(&mut self, input: &[u8], eof: bool) -> String {
        if input.is_empty() && self.utf8_tail.is_empty() {
            return String::new();
        }
        let mut data = std::mem::take(&mut self.utf8_tail);
        data.extend_from_slice(input);
        let mut out = String::new();
        let mut pos = 0;
        while pos < data.len() {
            match std::str::from_utf8(&data[pos..]) {
                Ok(s) => {
                    out.push_str(s);
                    pos = data.len();
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid > 0 {
                        out.push_str(
                            std::str::from_utf8(&data[pos..pos + valid])
                                .expect("valid UTF-8 prefix"),
                        );
                        pos += valid;
                    }
                    match e.error_len() {
                        Some(bad) => {
                            out.push('\u{fffd}');
                            pos += bad;
                        }
                        None if eof => {
                            out.push('\u{fffd}');
                            pos = data.len();
                        }
                        None => break,
                    }
                }
            }
        }
        self.utf8_tail.extend_from_slice(&data[pos..]);
        out
    }

    fn process(&mut self, eof: bool) -> Vec<u8> {
        let mut out = String::new();
        loop {
            if self.overlong {
                if let Some(pos) = self.pending.find('\n') {
                    let discarded: String = self.pending.drain(..=pos).collect();
                    self.scan_begin(&discarded);
                    out.push('\n');
                    self.overlong = false;
                } else {
                    self.scan_begin(&self.pending.clone());
                    self.pending.clear();
                    break;
                }
                continue;
            }
            match self.pending.find('\n') {
                Some(pos) if pos < STREAM_LINE_MAX => {
                    let line: String = self.pending.drain(..=pos).collect();
                    self.emit_line(&line, &mut out);
                }
                Some(pos) => {
                    let discarded: String = self.pending.drain(..=pos).collect();
                    self.scan_begin(&discarded);
                    out.push_str("[overlong line omitted for safe redaction]\n");
                }
                None => {
                    if self.pending.len() > STREAM_LINE_MAX {
                        self.scan_begin(&self.pending.clone());
                        self.pending.clear();
                        out.push_str("[overlong line omitted for safe redaction]");
                        self.overlong = true;
                    }
                    break;
                }
            }
        }
        if eof {
            if self.overlong {
                self.scan_begin(&self.pending.clone());
                self.pending.clear();
                out.push('\n');
                self.overlong = false;
            } else if !self.pending.is_empty() {
                let line = std::mem::take(&mut self.pending);
                self.emit_line(&line, &mut out);
            }
            if let Some(kind) = self.pem.take() {
                out.push_str("-----END ");
                out.push_str(&kind);
                out.push_str("PRIVATE KEY-----\n");
            }
        }
        out.into_bytes()
    }

    /// Detect a private-key begin marker even inside an omitted overlong line,
    /// so a crafted stream cannot use that line to hide the start of a key
    /// whose following lines would otherwise be emitted.
    fn scan_begin(&mut self, text: &str) {
        if self.pem.is_some() || text.is_empty() {
            return;
        }
        let mut combined = self.pem_scan_tail.clone();
        combined.push_str(text);
        if let Some(caps) = PEM_BEGIN.captures(&combined) {
            self.pem = Some(
                caps.get(1)
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default(),
            );
        }
        let start = combined.len().saturating_sub(PEM_SCAN_TAIL);
        let start = boundary_ceil(&combined, start);
        self.pem_scan_tail = combined[start..].to_string();
    }

    fn emit_line(&mut self, line: &str, out: &mut String) {
        if let Some(kind) = self.pem.clone() {
            if let Some(end) = PEM_END.find(line) {
                out.push_str("-----END ");
                out.push_str(&kind);
                out.push_str("PRIVATE KEY-----");
                out.push_str(&scrub(&line[end.end()..]));
                self.pem = None;
            }
            return;
        }
        let Some(begin) = PEM_BEGIN.captures(line) else {
            out.push_str(&scrub(line));
            return;
        };
        let marker = begin.get(0).expect("whole begin match");
        out.push_str(&scrub(&line[..marker.start()]));
        let kind = begin
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        out.push_str("-----BEGIN ");
        out.push_str(&kind);
        out.push_str("PRIVATE KEY-----\n[redacted]\n");
        let suffix = &line[marker.end()..];
        if let Some(end) = PEM_END.find(suffix) {
            out.push_str("-----END ");
            out.push_str(&kind);
            out.push_str("PRIVATE KEY-----");
            out.push_str(&scrub(&suffix[end.end()..]));
        } else {
            self.pem = Some(kind);
        }
    }
}

fn boundary_ceil(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// True when `name` is entirely a secret-bearing environment variable name
/// under the same segment rules as the assignment scrubber.
pub(crate) fn env_name_is_secret(name: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("(?i)^{NAME}$")).expect("env name pattern"));
    RE.is_match(name)
}

/// `text` with credentials replaced by `[redacted]`.
pub(crate) fn scrub(text: &str) -> Cow<'_, str> {
    let mut out = Cow::Borrowed(text);
    for (re, with) in PATTERNS.iter() {
        if let Cow::Owned(s) = re.replace_all(&out, *with) {
            out = Cow::Owned(s);
        }
    }
    out
}

/// A call's arguments with the credentials masked: in every text, and the
/// whole value of a field whose name says it holds one. Texts longer than
/// `max` bytes are cut.
pub(crate) fn arguments(args: &serde_json::Value, max: usize) -> serde_json::Value {
    use serde_json::Value;
    let secret = |key: &str, v: &Value| {
        !matches!(v, Value::Null | Value::Bool(_) | Value::Number(_))
            && env_name_is_secret(&key.replace('-', "_"))
    };
    match args {
        Value::String(s) => crate::ask_output::clip(&scrub(s), max).into(),
        Value::Array(all) => all.iter().map(|v| arguments(v, max)).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                let shown = if secret(k, v) {
                    MASK.into()
                } else {
                    arguments(v, max)
                };
                (k.clone(), shown)
            })
            .collect(),
        other => other.clone(),
    }
}

/// Diagnostic excerpts are hostile by default: in addition to the ordinary
/// credential shapes, hide space-separated secret flags, shell environment
/// assignments with secret-bearing names, authorization headers and opaque
/// high-entropy tokens down to 20 characters.
pub(crate) fn scrub_diagnostic(text: &str) -> String {
    static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            // `--api-key VALUE`, `--token VALUE`, `-k VALUE`, including a
            // quoted value. The assignment forms are covered above.
            (
                r#"(?i)(^|\s)(--[A-Za-z0-9_-]*(?:api[_-]?key|token|secret|password|passwd)[A-Za-z0-9_-]*|-k)\s+(?:"[^"\n]{1,}"|'[^'\n]{1,}'|[^\s"']{4,})"#,
                "$1$2 [redacted]",
            ),
            // `-H 'Authorization: ...'`, whatever auth scheme the value uses.
            (
                r#"(?i)(^|\s)(-H\s+["']?Authorization\s*:\s*)[^"'\r\n]{4,}"#,
                "$1$2[redacted]",
            ),
            // `NAME=VALUE` for any NAME containing KEY, TOKEN, SECRET or
            // PASSWORD. Diagnostics prefer false positives to leaked keys.
            (
                r#"(?i)\b([A-Za-z_][A-Za-z0-9_]*(?:KEY|TOKEN|SECRET|PASSWORD)[A-Za-z0-9_]*)\s*=\s*(?:"[^"\n]{1,}"|'[^'\n]{1,}'|[^\s"',;]{1,})"#,
                "$1=[redacted]",
            ),
        ]
        .iter()
        .map(|(p, with)| (Regex::new(p).expect("valid diagnostic redaction pattern"), *with))
        .collect()
    });
    let mut out = scrub(text).into_owned();
    for (re, with) in PATTERNS.iter() {
        out = re.replace_all(&out, *with).into_owned();
    }
    redact_opaque_tokens(&out)
}

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '-' | '=')
}

fn shannon_entropy(token: &str) -> f64 {
    let mut counts = [0usize; 256];
    for b in token.bytes() {
        counts[b as usize] += 1;
    }
    let len = token.len() as f64;
    counts
        .iter()
        .filter(|n| **n > 0)
        .map(|n| {
            let p = *n as f64 / len;
            -p * p.log2()
        })
        .sum()
}

/// A conservative opaque-token test: random-looking ASCII, not merely a long
/// English word or repeated string. Hex-like secrets pass through the digit /
/// letter character-class mix; very high entropy single-alphabet tokens pass
/// on entropy alone.
fn opaque_token(token: &str) -> bool {
    if token.len() < 20 || !token.is_ascii() {
        return false;
    }
    let entropy = shannon_entropy(token);
    let mut classes = 0;
    classes += token.bytes().any(|b| b.is_ascii_lowercase()) as usize;
    classes += token.bytes().any(|b| b.is_ascii_uppercase()) as usize;
    classes += token.bytes().any(|b| b.is_ascii_digit()) as usize;
    classes += token.bytes().any(|b| !b.is_ascii_alphanumeric()) as usize;
    entropy >= 4.5 || (entropy >= 3.7 && classes >= 2)
}

fn redact_opaque_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = None;
    for (i, c) in text.char_indices() {
        if token_char(c) {
            start.get_or_insert(i);
        } else {
            if let Some(s) = start.take() {
                let token = &text[s..i];
                out.push_str(if opaque_token(token) { MASK } else { token });
            }
            out.push(c);
        }
    }
    if let Some(s) = start {
        let token = &text[s..];
        out.push_str(if opaque_token(token) { MASK } else { token });
    }
    out
}

/// Scrub a transcript item's credential-bearing fields in place: user and
/// assistant text, tool-call argument JSON, compaction and reasoning
/// summaries. `ToolResult.output` is already scrubbed where it is
/// recorded; `Reasoning.encrypted` is an opaque provider blob and must be
/// replayed verbatim, so it is left alone.
pub(crate) fn scrub_item(item: &mut crate::types::Item) {
    use crate::types::Item;
    let text = match item {
        Item::User { text, .. }
        | Item::Assistant { text }
        | Item::Compaction { summary: text }
        | Item::Reasoning { summary: text, .. }
        | Item::ToolCall {
            arguments: text, ..
        } => text,
        Item::ToolResult { .. } => return,
    };
    if let Cow::Owned(clean) = scrub(text) {
        *text = clean;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_scrub_covers_flags_env_headers_and_opaque_tokens() {
        let input = "curl --api-key abcdef1234567890xyz --token tok-abcdef1234567890                      -H 'Authorization: Token abcdefghijklmnopqrstuvwxyz'                      CUSTOM_KEY=customvalue123 REFRESH_TOKEN=refreshvalue123                      opaque=0123456789abcdef0123456789abcdef";
        let out = scrub_diagnostic(input);
        for secret in [
            "abcdef1234567890xyz",
            "tok-abcdef1234567890",
            "abcdefghijklmnopqrstuvwxyz",
            "customvalue123",
            "refreshvalue123",
            "0123456789abcdef0123456789abcdef",
        ] {
            assert!(!out.contains(secret), "{secret} leaked: {out}");
        }
        assert!(out.contains("--api-key [redacted]"), "{out}");
        assert!(out.contains("--token [redacted]"), "{out}");
        assert!(out.contains("Authorization: [redacted]"), "{out}");
        assert!(out.contains("CUSTOM_KEY=[redacted]"), "{out}");
        assert!(out.contains("REFRESH_TOKEN=[redacted]"), "{out}");

        for ordinary in [
            "antidisestablishmentarianism",
            "abcdefghijklmnopqrst",
            "aaaaaaaaaaaaaaaaaaaa",
        ] {
            assert_eq!(scrub_diagnostic(ordinary), ordinary);
        }
    }

    #[test]
    fn masks_assignments_in_numbered_reads_and_search_results() {
        for prefix in [
            "",
            "     1\t",
            "config.env:1: ",
            "config.env-2- ",
            "dir:with:colons/config.env:12: ",
        ] {
            let input = format!("{prefix}DATABASE_PASSWORD=super_secret_123\n");
            assert_eq!(
                scrub(&input),
                format!("{prefix}DATABASE_PASSWORD=[redacted]\n")
            );
        }
    }

    #[test]
    fn masks_known_token_shapes() {
        let cases = [
            "OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz0123",
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "aws AKIAIOSFODNN7EXAMPLE here",
            "curl -H 'Authorization: Bearer abcdefghijklmnop.qrstuvwx'",
            "xoxb-1234567890-abcdefghij",
            "stripe sk_live_abcdefghijklmnop",
            "HF_TOKEN=hf_abcdefghijklmnopqrstuvwxyz012345",
            "npm token npm_abcdefghijklmnopqrstuvwxyz0123456789",
            "pypi token pypi-AgEIcHlwaS5vcmc_abcdefghijklmnopqrst",
            "sendgrid SG.abcdefghijklmnopqrstuv.abcdefghijklmnopqrstuvwxyz012345",
            // A JWT: header, payload and signature segments.
            "jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ];
        for case in cases {
            let out = scrub(case);
            assert!(out.contains("[redacted]"), "{case} -> {out}");
        }
        assert_eq!(
            scrub("export GITHUB_TOKEN=abcdef123456"),
            "export GITHUB_TOKEN=[redacted]"
        );
        assert_eq!(
            scrub("aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            "aws_secret_access_key = [redacted]"
        );
        let pem =
            "a\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nabc\n-----END RSA PRIVATE KEY-----\nb";
        let out = scrub(pem);
        assert!(
            !out.contains("MIIEow") && out.starts_with("a\n") && out.ends_with("\nb"),
            "{out}"
        );
    }

    #[test]
    fn masks_url_credentials_but_not_ports_or_hosts() {
        for case in [
            "git clone https://x-access-token:ghp_abcdefghijklmnop@github.com/o/r.git",
            "curl https://admin:hunter2@example.com/v1",
            "fetch http://user:pa%24ss@data.example.com/x",
        ] {
            let out = scrub(case);
            assert!(
                !out.contains("hunter2") && !out.contains("secretpw") && !out.contains("ghp_"),
                "{case} -> {out}"
            );
            assert!(out.contains("://[redacted]@"), "{case} -> {out}");
        }
        assert_eq!(
            scrub("https://admin:hunter2@example.com/v1"),
            "https://[redacted]@example.com/v1"
        );
        // Any scheme that carries userinfo loses its credentials:
        // postgres/mysql/redis/amqp/mongodb URLs, userless redis auth.
        for case in [
            "DATABASE_URL=postgres://admin:hunter2@db.example/app",
            "mysql://root:p%40ss@localhost/db",
            "redis://:s3cret-pass@cache.example:6379/0",
            "amqp://guest:guest@mq.example/vhost",
            "mongodb+srv://u:p@cluster0.example.net/db",
            "ftp://anon:pw@files.example/x",
        ] {
            let out = scrub(case);
            assert!(
                !out.contains("hunter2")
                    && !out.contains("p%40ss")
                    && !out.contains("s3cret")
                    && !out.contains("guest:guest")
                    && !out.contains(":p@")
                    && !out.contains(":pw@"),
                "{case} -> {out}"
            );
            assert!(out.contains("://[redacted]@"), "{case} -> {out}");
        }
        // Ports, plain hosts, IPv6 literals and user-only URLs are untouched.
        for plain in [
            "https://example.com:8443/v1/models",
            "http://[2001:db8::1]:8080/x",
            "https://user@example.com/x",
            "see https://docs.rs/tokio and http://93.184.216.34/",
        ] {
            assert!(
                matches!(scrub(plain), Cow::Borrowed(_)),
                "{plain} -> {}",
                scrub(plain)
            );
        }
    }

    #[test]
    fn masks_lowercase_colon_quoted_and_netrc_assignments() {
        for (case, want) in [
            ("api_key=abcdef123456", "api_key=[redacted]"),
            ("password = hunter2xyz", "password = [redacted]"),
            ("client_secret: abc123def456", "client_secret: [redacted]"),
            ("DB_PASS=p%40ssword!", "DB_PASS=[redacted]"),
            ("ssh_key = ~/.ssh/id", "ssh_key = [redacted]"),
            ("sentry_dsn=abc123def456", "sentry_dsn=[redacted]"),
            ("seed_phrase=witchcollapse", "seed_phrase=[redacted]"),
            // Mid-line inside a JSON string.
            (
                "{\"content\":\"API_KEY=abcdef123456\"}",
                "{\"content\":\"API_KEY=[redacted]\"}",
            ),
            ("password = \"hunter2xyz\"", "password = \"[redacted]\""),
            (
                "{\"api_key\": \"abc123def456\"}",
                "{\"api_key\": \"[redacted]\"}",
            ),
            (
                "machine mail.example login bob password s3cretpw",
                "machine mail.example login bob password [redacted]",
            ),
            (
                "db.example:5432:app:admin:hunter2",
                "db.example:5432:app:admin:[redacted]",
            ),
        ] {
            assert_eq!(scrub(case), want, "{case}");
        }
    }

    #[test]
    fn scrubs_persisted_item_fields() {
        let mut call = crate::types::Item::ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: "{\"path\":\".env\",\"content\":\"API_KEY=abcdef123456\"}".into(),
        };
        scrub_item(&mut call);
        let crate::types::Item::ToolCall { arguments, .. } = &call else {
            panic!()
        };
        // The argument JSON is still valid, its secret value masked.
        assert!(serde_json::from_str::<serde_json::Value>(arguments).is_ok());
        assert!(!arguments.contains("abcdef123456"), "{arguments}");

        for mut item in [
            crate::types::Item::user("use ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            crate::types::Item::Assistant {
                text: "token hf_abcdefghijklmnopqrstuvwxyz012345".into(),
            },
            crate::types::Item::Compaction {
                summary: "key sk-abcdefghijklmnopqrstuvwxyz012345".into(),
            },
        ] {
            scrub_item(&mut item);
            let v = serde_json::to_value(&item).unwrap();
            assert!(v.to_string().contains("[redacted]"), "{v}");
        }
        // Reasoning provider blobs stay verbatim.
        let mut r = crate::types::Item::Reasoning {
            id: None,
            summary: "sk-abcdefghijklmnopqrstuvwxyz012345".into(),
            encrypted: Some("ghp_abcdefghijklmnopqrstuvwxyz0123456789".into()),
        };
        scrub_item(&mut r);
        let v = serde_json::to_value(&r).unwrap();
        assert!(v["summary"].as_str().unwrap().contains("[redacted]"));
        assert_eq!(
            v["encrypted"].as_str().unwrap(),
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789"
        );
    }

    #[test]
    fn stream_scrubs_secrets_split_across_chunks() {
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let line = format!("before aws_secret_access_key = {secret} after\nnext line\n");
        let split = line.find(secret).unwrap() + 11;
        let mut stream = StreamScrub::default();
        let mut stored = stream.push(&line.as_bytes()[..split]);
        assert!(stored.is_empty(), "partial lines stay buffered");
        stored.extend_from_slice(&stream.push(&line.as_bytes()[split..]));
        stored.extend_from_slice(&stream.finish());
        let stored = String::from_utf8(stored).unwrap();
        assert!(!stored.contains(secret), "{stored}");
        assert!(
            stored.contains("aws_secret_access_key = [redacted]"),
            "{stored}"
        );
        assert!(stored.contains("next line"), "{stored}");
    }

    #[test]
    fn stream_matches_batch_scrub_for_line_oriented_secrets() {
        let cases = [
            "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\nnext\n",
            "before sk-abcdefghijklmnopqrstuvwxyz012345 after\n",
            "password = hunter2xyz\nplain\n",
            "see https://user:password123@example.com/path now\n",
            "Authorization: Bearer abcdefghijklmnop123456\n",
            "machine mail.example login bob password s3cretpw\n",
            "partial final api_key=abcdef123456",
        ];
        for text in cases {
            let want = scrub(text).into_owned();
            for width in [1, 3, 7, 8192] {
                let mut stream = StreamScrub::default();
                let mut stored = Vec::new();
                for chunk in text.as_bytes().chunks(width) {
                    stored.extend_from_slice(&stream.push(chunk));
                }
                stored.extend_from_slice(&stream.finish());
                assert_eq!(
                    String::from_utf8(stored).unwrap(),
                    want,
                    "width {width}: {text}"
                );
            }
        }
    }

    #[test]
    fn stream_suppresses_multiline_private_keys() {
        let text = concat!(
            "pre\n",
            "-----BEGIN PRIVATE KEY-----\n",
            "abcdefghijklmnopqrstuvwxyz0123456789\n",
            "more-base64-but-not-a-token-value\n",
            "-----END PRIVATE KEY-----\n",
            "after\n"
        );
        let mut stream = StreamScrub::default();
        let mut stored = Vec::new();
        for chunk in text.as_bytes().chunks(7) {
            stored.extend_from_slice(&stream.push(chunk));
        }
        stored.extend_from_slice(&stream.finish());
        let stored = String::from_utf8(stored).unwrap();
        assert!(
            stored.contains("-----BEGIN PRIVATE KEY-----\n[redacted]"),
            "{stored}"
        );
        assert!(
            !stored.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
            "{stored}"
        );
        assert!(
            stored.contains("-----END PRIVATE KEY-----\nafter"),
            "{stored}"
        );
    }

    #[test]
    fn leaves_ordinary_code_alone() {
        for text in [
            "let token = tokens.next();",
            "password: String,",
            "commit 4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            "fn bearer(token: &str) -> String",
            "API_KEY=",
            "task-runner sk-short",
            // `key`/`pass`/`seed` inside one identifier segment do not count.
            "monkey = bananas",
            "keyboard = qwerty",
            "parses tokens fine",
        ] {
            assert!(
                matches!(scrub(text), Cow::Borrowed(_)),
                "{text} -> {}",
                scrub(text)
            );
        }
    }
}
