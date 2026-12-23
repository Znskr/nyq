//! What `nyq doctor config` says about the environment.

use crate::settings::schema::closest;

/// Every `NYQ_` variable nyq or its installer reads.
const KNOWN: &[&str] = &[
    "NYQ_AGENT_EFFORT",
    "NYQ_ANTHROPIC_BASE_URL",
    "NYQ_API_KEY",
    "NYQ_AUTO_COMPACT",
    "NYQ_AUTO_COMPACT_PERCENT",
    "NYQ_AUTO_UPGRADE",
    "NYQ_BACKGROUND_MAX_ENTRIES",
    "NYQ_BACKGROUND_MAX_OUTPUT_BYTES",
    "NYQ_BACKGROUND_MAX_PROCS",
    "NYQ_BASE_URL",
    "NYQ_CLASSIFIER_MODEL",
    "NYQ_CODEX_AUTH",
    "NYQ_CONTEXT_WINDOW",
    "NYQ_DEBUG",
    "NYQ_DEBUG_RECORD",
    "NYQ_DEBUG_RECORD_SILENT_BANNER",
    "NYQ_DEEPSEEK_BASE_URL",
    "NYQ_DEFER_TOOLS",
    "NYQ_DEVELOPER_TEAM_ID",
    "NYQ_EXTENSION_DIR",
    "NYQ_HOME",
    "NYQ_INSTALL_DIR",
    "NYQ_MAX_AGENT_COST_USD",
    "NYQ_MAX_AGENT_SECONDS",
    "NYQ_MAX_AGENT_STEPS",
    "NYQ_MAX_OUTPUT_TOKENS",
    "NYQ_MCP_DIRECT_SCHEMAS",
    "NYQ_MODEL",
    "NYQ_MODELS_DEV_URL",
    "NYQ_NO_OPEN_BROWSER",
    "NYQ_NO_UPDATE_CHECK",
    "NYQ_OPENCODE_BASE_URL",
    "NYQ_OPENCODE_GO_BASE_URL",
    "NYQ_PERMISSION_MODE",
    "NYQ_PROFILE",
    "NYQ_PROVIDER",
    "NYQ_RECORD",
    "NYQ_RECORD_INPUT",
    "NYQ_RECORD_REQUESTS",
    "NYQ_REQUEST_RETRIES_AFTER_SEND",
    "NYQ_REQUEST_TIMEOUT",
    "NYQ_REQUEST_TIMEOUT_SECS",
    "NYQ_REQUIRE_SIGNED_UPGRADES",
    "NYQ_SANDBOX_ALLOW_CREDENTIALS",
    "NYQ_SANDBOX_GIT_STRICT",
    "NYQ_SANDBOX_GIT_WRITABLE",
    "NYQ_SANDBOX_HELPER",
    "NYQ_SANDBOX_UNIX",
    "NYQ_SOUND",
    "NYQ_THEME",
    "NYQ_TRACE",
    "NYQ_TRACE_LOG",
    "NYQ_VERSION",
    "NYQ_VISION_MODEL",
    "NYQ_XAI_BASE_URL",
    "NYQ_ZALTHAR_API_URL",
    "NYQ_ZALTHAR_APP_URL",
    "NYQ_ZALTHAR_BASE_URL",
    "NYQ_ZALTHAR_MODEL",
];

/// Families of names that are set by nyq itself or by tests.
const INTERNAL: &[&str] = &[
    "NYQ_SANDBOX_SOURCE_",
    "NYQ_MCP_FD",
    "NYQ_MCP_TEST_",
    "NYQ_TEST_",
];

const WHOLE: &[&str] = &[
    "NYQ_BACKGROUND_MAX_ENTRIES",
    "NYQ_BACKGROUND_MAX_OUTPUT_BYTES",
    "NYQ_BACKGROUND_MAX_PROCS",
    "NYQ_CONTEXT_WINDOW",
    "NYQ_MAX_AGENT_SECONDS",
    "NYQ_MAX_AGENT_STEPS",
    "NYQ_MAX_OUTPUT_TOKENS",
    "NYQ_REQUEST_RETRIES_AFTER_SEND",
    "NYQ_REQUEST_TIMEOUT",
    "NYQ_REQUEST_TIMEOUT_SECS",
];

/// Misspelled `NYQ_` names and values nyq cannot use. Only the name of a
/// variable that may hold a secret is ever repeated.
pub fn problems(vars: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
    let mut out = Vec::new();
    for (name, value) in vars {
        let value = value.trim();
        if name.starts_with("NYQ_") && !KNOWN.contains(&name.as_str()) {
            if !INTERNAL.iter().any(|p| name.starts_with(p)) {
                let near = closest(&name, KNOWN.iter().copied())
                    .map(|k| format!(" (did you mean {k}?)"))
                    .unwrap_or_default();
                out.push(format!("nyq does not read {name}{near}"));
            }
            continue;
        }
        if value.is_empty() {
            continue;
        }
        let wanted = match name.as_str() {
            n if WHOLE.contains(&n) => value.parse::<u64>().is_err().then_some("a whole number"),
            "NYQ_MAX_AGENT_COST_USD" => value.parse::<f64>().is_err().then_some("a number"),
            "NYQ_AGENT_EFFORT" => {
                (!["low", "medium", "high"].contains(&value)).then_some("low, medium or high")
            }
            "NYQ_PERMISSION_MODE" => crate::permissions::Mode::parse(value)
                .is_none()
                .then_some("ask, auto or full-access"),
            "NYQ_THEME" => {
                if let Err(e) = crate::themes::check(&crate::config::home(), value) {
                    out.push(format!("NYQ_THEME: {e:#}"));
                }
                None
            }
            _ => None,
        };
        if let Some(wanted) = wanted {
            out.push(format!("{name}={value}: must be {wanted}"));
        }
        if let Some(problem) = crate::http::proxy_problem(&name, value) {
            out.push(problem);
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variable_in_the_source_is_known() {
        fn scan(dir: &std::path::Path, out: &mut Vec<String>) {
            for path in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
                if path.is_dir() {
                    scan(&path, out);
                } else if path.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    out.extend(text.split("\"NYQ_").skip(1).filter_map(|rest| {
                        let (name, _) = rest.split_once('"')?;
                        let upper = |c: char| c.is_ascii_uppercase() || c == '_';
                        name.chars().all(upper).then(|| format!("NYQ_{name}"))
                    }));
                }
            }
        }
        let mut found = Vec::new();
        scan(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.len() > 50);
        for name in found
            .iter()
            .filter(|n| !["NYQ_", "NYQ_THEM"].contains(&n.as_str()))
        {
            assert!(
                KNOWN.contains(&name.as_str()) || INTERNAL.iter().any(|p| name.starts_with(p)),
                "add {name} to KNOWN"
            );
        }
    }

    #[test]
    fn names_and_values_are_checked() {
        let vars = [
            ("NYQ_THEM", "dark"),
            ("NYQ_MAX_AGENT_STEPS", "many"),
            ("NYQ_MAX_OUTPUT_TOKENS", "4000"),
            ("NYQ_API_KEY", "secret-value"),
            ("HTTPS_PROXY", "socks5://user:pw@localhost:1080"),
            ("PATH", "/bin"),
        ];
        let found = problems(vars.map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found[0].starts_with("HTTPS_PROXY") && !found[0].contains("pw"),
            "{found:?}"
        );
        assert_eq!(found[1], "NYQ_MAX_AGENT_STEPS=many: must be a whole number");
        assert_eq!(
            found[2],
            "nyq does not read NYQ_THEM (did you mean NYQ_THEME?)"
        );
    }
}
