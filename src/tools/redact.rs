//! Scrub credentials from tool output before the model or the session file
//! sees it. Only distinctive token shapes are replaced, so ordinary source
//! code (`let token = next();`) reads unchanged.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

const MASK: &str = "[redacted]";

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    // A variable name counts as sensitive when a secret keyword fills a
    // `_`-separated segment: `DB_PASS`, `client_secret` and
    // `AWS_SECRET_ACCESS_KEY` match; `monkey` and `keyboard` do not (the
    // keyword is not a whole segment).
    const NAME: &str = r"(?:[A-Za-z0-9]+_)*(?:API_?KEY|APIKEY|TOKEN|SECRET|PASSWORD|PASSWD|PASS|PRIVATE_?KEY|ACCESS_?KEY|SSH_?KEY|CLIENT_?SECRET|DSN|JWT|MNEMONIC|SEED(?:_?PHRASE)?|KEY)(?:_[A-Za-z0-9]+)*";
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
