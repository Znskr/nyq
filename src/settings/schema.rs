//! What each setting takes: for unknown-key checks, `nyq config schema` and
//! completion. [`super::Settings`] stays the authority on types.

use serde_json::{json, Map, Value};

use super::{Settings, PROJECT_KEYS};

/// What a setting's value may be, where its default does not say.
pub enum Kind {
    /// The type of the default value (a table: of each default in it).
    Default,
    OneOf(&'static [&'static str]),
    Switch,
    Text,
    Whole,
    Number,
    List,
    Table,
}
use Kind::*;

/// Every key of settings.toml, with a line on what it does.
pub const KEYS: &[(&str, Kind, &str)] = &[
    ("provider", Text, "the provider for new sessions"),
    ("models", Table, "the model for each provider"),
    ("effort", Text, "default reasoning effort, or auto"),
    (
        "fast_mode",
        Default,
        "faster inference where the model offers it",
    ),
    (
        "permission_mode",
        OneOf(&["ask", "auto", "yolo", "full-access"]),
        "ask prompts, auto lets a classifier decide, full-access never asks",
    ),
    (
        "classifier_model",
        Text,
        "the model that reviews calls in auto mode",
    ),
    (
        "sandbox",
        OneOf(&["workspace-write", "read-only", "off"]),
        "the sandbox when --sandbox is not given",
    ),
    (
        "sandbox_shared_caches",
        Default,
        "let sandboxed commands write the shared package caches",
    ),
    (
        "sandbox_env_passthrough",
        List,
        "secret environment names sandboxed commands may see",
    ),
    (
        "read_before_edit",
        Default,
        "refuse edits to files not read this session",
    ),
    (
        "auto_compact",
        Default,
        "compact at this percent of the context window; 0 is never",
    ),
    (
        "sound",
        OneOf(&["off", "on", "max"]),
        "chime after long turns, or after every turn",
    ),
    (
        "notifications",
        Default,
        "desktop notifications for long turns and prompts",
    ),
    (
        "notify_after_secs",
        Default,
        "a turn counts as long after this many seconds",
    ),
    (
        "statusline",
        Default,
        "which status line segments are shown",
    ),
    (
        "prompt_history",
        Default,
        "save sent prompts to the history file",
    ),
    (
        "auto_upgrade",
        Default,
        "install new releases in the background",
    ),
    (
        "upgrade_require_signature",
        Default,
        "refuse a macOS update whose signature cannot be verified",
    ),
    (
        "ci_env_passthrough",
        List,
        "secret environment names the CI profile passes on",
    ),
    (
        "ci_trust_repo",
        Default,
        "load repository instruction files in the CI profile",
    ),
    (
        "ci_allow_network_git",
        Default,
        "allow network git commands in the CI profile",
    ),
    (
        "ci_allowed_commands",
        List,
        "commands the CI profile may run",
    ),
    (
        "macos_allow_pasteboard",
        Default,
        "let sandboxed macOS commands use the pasteboard",
    ),
    (
        "max_agent_steps",
        Whole,
        "model round-trips per turn; 0 is unlimited",
    ),
    (
        "max_agent_cost_usd",
        Number,
        "dollars one turn may cost; 0 is unlimited",
    ),
    (
        "max_agent_seconds",
        Whole,
        "seconds one turn may take; 0 is unlimited",
    ),
    (
        "agent_effort",
        OneOf(&["low", "medium", "high"]),
        "how much nyq checks its own code changes",
    ),
    (
        "max_output_tokens",
        Whole,
        "output limit of each model request",
    ),
    (
        "slash_menu_categories",
        Default,
        "show categories in slash-command results",
    ),
    ("theme", Text, "auto, dark, light or a named theme"),
    (
        "theme_colors",
        Table,
        "colors that replace single roles of the theme",
    ),
    (
        "ui_style",
        OneOf(&["classic", "fancy"]),
        "plain bars, or boxes and marks",
    ),
    (
        "collapse_tool_calls",
        Default,
        "show finished tool groups as one line",
    ),
    (
        "startup_scrollback",
        Default,
        "start at the top of the screen",
    ),
    ("disabled_tools", List, "tools never offered to the model"),
    (
        "enabled_tools",
        List,
        "when set, the only tools offered to the model",
    ),
    (
        "context",
        Default,
        "load project instruction files such as AGENTS.md",
    ),
    (
        "max_tool_result_bytes",
        Whole,
        "tool results over this size are stored and shown shortened",
    ),
    (
        "command_timeout_secs",
        Whole,
        "default timeout of shell commands",
    ),
    (
        "request_timeout_secs",
        Default,
        "how long to wait for a model to start answering",
    ),
    (
        "request_retries_after_send",
        Default,
        "retries after a request may have reached the provider",
    ),
    (
        "provider_stream_limits",
        Default,
        "limits of one streamed answer",
    ),
    ("disabled_skills", List, "skills never offered to the model"),
    (
        "skill_symlink_authorities",
        List,
        "folders outside your home that linked skills may live in",
    ),
    ("workset", Default, "the working set of open files"),
    ("intents", Default, "the intent log"),
    ("acp", Default, "options for editors"),
    (
        "context_limits",
        Table,
        "how much skill, MCP and project text the model gets",
    ),
    ("workspaces", Table, "settings for single folders, by path"),
    ("extensions", Table, "extensions to turn off: NAME = false"),
    ("agents", Table, "external agents: agents.external.NAME"),
    ("features", Table, "experimental switches"),
    (
        "tier",
        Table,
        "models for the easy and hard parts of a task",
    ),
    ("verify", Table, "background verification"),
    ("headless", Switch, "always run in print mode (profiles)"),
];

/// Keys that were allowed under another name; both still load.
const OLDER: &[(&str, &str)] = &[("request_timeout", "request_timeout_secs")];

/// The entry of `words` a misspelled `word` most likely meant.
pub fn closest<'a>(word: &str, words: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let word = word.to_ascii_lowercase();
    words
        .into_iter()
        .map(|w| (strsim::osa_distance(&w.to_ascii_lowercase(), &word), w))
        .filter(|(d, _)| *d <= (word.chars().count() / 3).max(1))
        .min_by_key(|(d, _)| *d)
        .map(|(_, w)| w)
}

/// Keys of a settings file that nyq does not know, each with the closest one
/// it does, older names, and words a setting does not take.
pub fn problems(map: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    check(map, "", KEYS.iter().map(|k| k.0).collect(), &mut out);
    let defaults = serde_json::to_value(Settings::default()).unwrap_or_default();
    for (table, value) in map {
        let (Some(value), Some(default)) = (value.as_object(), defaults[table].as_object()) else {
            continue;
        };
        let mut names: Vec<&str> = default.keys().map(String::as_str).collect();
        match table.as_str() {
            // Optional keys, and those only the task engine reads.
            "intents" => names.extend(["enabled", "required"]),
            "theme_colors" => continue,
            _ => {}
        }
        check(value, &format!("{table}."), names, &mut out);
    }
    for (folder, value) in map
        .get("workspaces")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if let Some(value) = value.as_object() {
            let names = KEYS.iter().map(|k| k.0).collect();
            check(value, &format!("workspaces.\"{folder}\"."), names, &mut out);
        }
    }
    out
}

fn check(map: &Map<String, Value>, prefix: &str, names: Vec<&str>, out: &mut Vec<String>) {
    for (key, kind, _) in KEYS {
        // The permission mode has older names, which its own check knows.
        if let (OneOf(allowed), Some(Value::String(v))) = (kind, map.get(*key)) {
            if *key != "permission_mode" && !allowed.contains(&v.as_str()) {
                let allowed = allowed.join(", ");
                out.push(format!(
                    "{prefix}{key} must be one of {allowed}, not \"{v}\""
                ));
            }
        }
    }
    for key in map
        .keys()
        .filter(|k| !names.contains(&k.as_str()) && *k != "$schema")
    {
        if let Some((_, new)) = OLDER.iter().find(|(old, _)| old == key) {
            out.push(format!("{prefix}{key} is an older name of {new}"));
        } else {
            let near = closest(key, names.iter().copied())
                .map(|k| format!(" (did you mean {k}?)"))
                .unwrap_or_default();
            out.push(format!("unknown setting {prefix}{key}{near}"));
        }
    }
}

/// The fixed values of a setting, for completion.
pub fn values(key: &str) -> Vec<&'static str> {
    match KEYS.iter().find(|k| k.0 == key) {
        Some((_, OneOf(values), _)) => values.to_vec(),
        Some((_, Switch, _)) => vec!["true", "false"],
        Some((_, Default, _)) => {
            let defaults = serde_json::to_value(Settings::default()).unwrap_or_default();
            if defaults[key].is_boolean() {
                vec!["true", "false"]
            } else {
                Vec::new()
            }
        }
        _ if key.starts_with("statusline.") => vec!["true", "false"],
        _ => Vec::new(),
    }
}

/// A JSON Schema of settings.toml, or of a project's file.
pub fn json_schema(project: bool) -> Value {
    let defaults = serde_json::to_value(Settings::default()).unwrap_or_default();
    let mut properties = Map::new();
    for (key, kind, about) in KEYS {
        if project && !PROJECT_KEYS.contains(key) {
            continue;
        }
        let mut entry = match kind {
            Default => of_default(&defaults[key]),
            Switch => json!({"type": "boolean"}),
            OneOf(values) => json!({"enum": values}),
            Text => json!({"type": "string"}),
            Whole => json!({"type": "integer", "minimum": 0}),
            Number => json!({"type": "number", "minimum": 0}),
            List => json!({"type": "array", "items": {"type": "string"}}),
            Table => json!({"type": "object"}),
        };
        if *key == "intents" {
            entry["properties"]["enabled"] = json!({"type": "boolean"});
            entry["properties"]["required"] = json!({"type": "boolean"});
        }
        entry["description"] = (*about).into();
        if let Some(default) = defaults.get(key).filter(|d| !d.is_object()) {
            entry["default"] = default.clone();
        }
        properties.insert((*key).into(), entry);
    }
    properties.insert("$schema".into(), json!({"type": "string"}));
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": if project { "nyq project settings" } else { "nyq settings" },
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
    })
}

fn of_default(value: &Value) -> Value {
    match value {
        Value::Bool(_) => json!({"type": "boolean"}),
        Value::Number(_) => json!({"type": "integer", "minimum": 0}),
        Value::Object(map) => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": map.iter().map(|(k, v)| {
                let mut entry = of_default(v);
                entry["default"] = v.clone();
                (k.clone(), entry)
            }).collect::<Map<_, _>>(),
        }),
        _ => json!({"type": "string"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_is_listed() {
        let source = include_str!("../settings.rs");
        let fields = source.split("pub struct Settings {").nth(1).unwrap();
        let fields = fields.split("\n}").next().unwrap();
        for name in fields.lines().filter_map(|l| l.strip_prefix("    pub ")) {
            let name = name.split(':').next().unwrap();
            assert!(
                name == "extra" || KEYS.iter().any(|k| k.0 == name),
                "add {name} to KEYS"
            );
        }
        for key in PROJECT_KEYS {
            assert!(KEYS.iter().any(|k| k.0 == *key), "{key}");
        }
    }

    #[test]
    fn unknown_keys_name_the_closest() {
        let map = json!({"fast_mod": true, "theme": "dark", "zzz": 1, "request_timeout": 5,
            "statusline": {"modle": true}, "$schema": "x",
            "workspaces": {"~/a": {"sond": "on", "sound": "loud"}}});
        let found = problems(map.as_object().unwrap());
        assert_eq!(
            found,
            [
                "unknown setting fast_mod (did you mean fast_mode?)",
                "unknown setting zzz",
                "request_timeout is an older name of request_timeout_secs",
                "unknown setting statusline.modle (did you mean model?)",
                "workspaces.\"~/a\".sound must be one of off, on, max, not \"loud\"",
                "unknown setting workspaces.\"~/a\".sond (did you mean sound?)",
            ]
        );
    }

    #[test]
    fn schema_has_types_and_values() {
        let schema = json_schema(false);
        assert_eq!(schema["properties"]["fast_mode"]["type"], "boolean");
        assert_eq!(schema["properties"]["ui_style"]["enum"][1], "fancy");
        let statusline = &schema["properties"]["statusline"]["properties"];
        assert_eq!(statusline["model"]["type"], "boolean");
        let project = json_schema(true);
        assert!(project["properties"]["sandbox"].is_null());
        assert_eq!(project["properties"]["sound"]["enum"][0], "off");
        assert_eq!(values("fast_mode"), ["true", "false"]);
    }
}
