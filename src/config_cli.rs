//! `nyq config` (settings from the shell) and `nyq completion`.

use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Subcommand, ValueEnum};
use serde_json::Value;

use crate::settings::{self, file, Settings};

/// Where to look, instead of the values in effect here.
#[derive(clap::Args, Default)]
#[group(multiple = false)]
pub struct From {
    /// Only what your settings file sets for every folder.
    #[arg(long)]
    global: bool,
    /// Only what your settings file sets for this folder.
    #[arg(long)]
    workspace: bool,
    /// Only what this project's .nyq/settings.toml sets.
    #[arg(long)]
    project: bool,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// List every setting with its value.
    List {
        /// Also say which layer set each value.
        #[arg(long)]
        show_origin: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        from: From,
    },
    /// Print one setting.
    Get {
        /// A key as `nyq config list` shows it, e.g. `theme` or `statusline.model`.
        key: String,
        #[arg(long)]
        show_origin: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        from: From,
    },
    /// Save a setting in your settings file.
    Set {
        key: String,
        /// Parsed as JSON; anything else is a string. Switches take on and off.
        value: String,
        /// Save it for this folder only.
        #[arg(long)]
        workspace: bool,
    },
    /// Remove a setting from your settings file, going back to the default.
    Unset {
        key: String,
        /// Remove only what is saved for this folder.
        #[arg(long)]
        workspace: bool,
    },
    /// Print a JSON Schema of settings.toml, for editors.
    Schema {
        /// Of a project's .nyq/settings.toml, which may set fewer keys.
        #[arg(long)]
        project: bool,
    },
    /// Print the path of your settings file.
    Path,
}

pub fn run(home: &Path, action: Option<ConfigCommand>) -> Result<()> {
    match action.unwrap_or(ConfigCommand::List {
        show_origin: false,
        json: false,
        from: From::default(),
    }) {
        ConfigCommand::List {
            show_origin,
            json,
            from,
        } => {
            let all = select(home, &from)?;
            if json {
                let out: serde_json::Map<String, Value> = all
                    .into_iter()
                    .map(|(k, e)| (k, if show_origin { e } else { e["value"].clone() }))
                    .collect();
                print(&(serde_json::to_string_pretty(&out)? + "\n"))?;
            } else {
                let lines: String = all
                    .iter()
                    .map(|(key, entry)| line(Some(key), entry, show_origin) + "\n")
                    .collect();
                print(&lines)?;
            }
        }
        ConfigCommand::Get {
            key,
            show_origin,
            json,
            from,
        } => {
            known(&key, None).map_err(|_| unknown(&key))?;
            let all = select(home, &from)?;
            // Optional settings have no value until they are set, and a
            // table is printed as one.
            let nothing = serde_json::json!({"value": null, "source": "default"});
            let entry = all.get(&key).cloned().or_else(|| table(&all, &key));
            let entry = entry.unwrap_or(nothing);
            match &entry["value"] {
                _ if json && show_origin => println!("{entry}"),
                value if json => println!("{value}"),
                Value::Null => println!("not set"),
                _ => println!("{}", line(None, &entry, show_origin)),
            }
        }
        ConfigCommand::Set {
            key,
            value,
            workspace,
        } => {
            let v = parse(&key, &value)?;
            let at = place(home, &key, workspace)?;
            file::write_changes(home, &[(at, Some(v.clone()))])?;
            println!("{key} = {}", text(&v));
            if let Some(entry) = overriding(home, &key, workspace) {
                eprintln!("note: {entry}");
            }
        }
        ConfigCommand::Unset { key, workspace } => {
            known(&key, None).map_err(|_| unknown(&key))?;
            file::write_changes(home, &[(place(home, &key, workspace)?, None)])?;
            println!("{key} unset");
            if let Some(entry) = overriding(home, &key, workspace) {
                eprintln!("note: {entry}");
            }
        }
        ConfigCommand::Schema { project } => {
            let schema = settings::schema::json_schema(project);
            print(&(serde_json::to_string_pretty(&schema)? + "\n"))?;
        }
        ConfigCommand::Path => println!("{}", file::user_path(home).display()),
    }
    Ok(())
}

/// Write to stdout; a reader that stopped early (`| head`) is not an error.
pub fn print(text: &str) -> Result<()> {
    use std::io::Write;
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

/// Every setting with its value and where that comes from.
pub(crate) fn resolved() -> serde_json::Map<String, Value> {
    let mut all = settings::dump_config()["settings"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    env_values(&mut all, |name| std::env::var(name).ok());
    all
}

/// Settings that a variable overrides, and the variable. Later ones win.
const FROM_ENV: &[(&str, &str)] = &[
    ("agent_effort", "NYQ_AGENT_EFFORT"),
    ("auto_compact", "NYQ_AUTO_COMPACT"),
    ("auto_upgrade", "NYQ_AUTO_UPGRADE"),
    ("classifier_model", "NYQ_CLASSIFIER_MODEL"),
    ("max_agent_cost_usd", "NYQ_MAX_AGENT_COST_USD"),
    ("max_agent_seconds", "NYQ_MAX_AGENT_SECONDS"),
    ("max_agent_steps", "NYQ_MAX_AGENT_STEPS"),
    ("max_output_tokens", "NYQ_MAX_OUTPUT_TOKENS"),
    ("permission_mode", "NYQ_PERMISSION_MODE"),
    ("provider", "NYQ_PROVIDER"),
    (
        "request_retries_after_send",
        "NYQ_REQUEST_RETRIES_AFTER_SEND",
    ),
    ("request_timeout_secs", "NYQ_REQUEST_TIMEOUT"),
    ("request_timeout_secs", "NYQ_REQUEST_TIMEOUT_SECS"),
    ("sound", "NYQ_SOUND"),
    ("theme", "NYQ_THEME"),
    ("upgrade_require_signature", "NYQ_REQUIRE_SIGNED_UPGRADES"),
];

/// Put the values that variables set over the saved ones.
fn env_values(all: &mut serde_json::Map<String, Value>, var: impl Fn(&str) -> Option<String>) {
    for (key, name) in FROM_ENV {
        let Some(raw) = var(name).filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        let raw = match (*key, raw.trim()) {
            ("auto_compact", v) if v != "off" => v.trim_end_matches('%'),
            ("auto_compact", _) => "0",
            ("sound", "0") => "off",
            ("sound", "1") => "on",
            ("upgrade_require_signature" | "auto_upgrade", "1") => "true",
            ("upgrade_require_signature" | "auto_upgrade", "0") => "false",
            (_, v) => v,
        };
        // nyq ignores a value that does not fit, so it is not in effect.
        let Ok(value) = parse(key, raw) else {
            continue;
        };
        // The variable can only turn this off, and signature checks only on.
        if (*key == "auto_upgrade" && value == true)
            || (*key == "upgrade_require_signature" && value == false)
        {
            continue;
        }
        let entry = serde_json::json!({"value": value, "source": format!("env:{name}")});
        all.insert((*key).into(), entry);
    }
}

/// The settings in effect, or those one layer sets.
fn select(home: &Path, from: &From) -> Result<serde_json::Map<String, Value>> {
    let cwd = std::env::current_dir()?;
    let (map, source) = if from.global {
        let mut map = file::read_user(home).map_err(anyhow::Error::msg)?;
        map.remove("workspaces");
        (map, "user")
    } else if from.workspace {
        let user = file::read_user(home).map_err(anyhow::Error::msg)?;
        (settings::workspace_overrides(&user, &cwd), "workspace")
    } else if from.project {
        let path = file::project_path(&cwd);
        (file::read(&path).map_err(anyhow::Error::msg)?, "project")
    } else {
        return Ok(resolved());
    };
    let entry = |(key, value)| (key, serde_json::json!({"value": value, "source": source}));
    Ok(settings::flat(&Value::Object(map))
        .into_iter()
        .map(entry)
        .collect())
}

/// The entries under `key.` as one table.
fn table(all: &serde_json::Map<String, Value>, key: &str) -> Option<Value> {
    let prefix = format!("{key}.");
    let inside: serde_json::Map<String, Value> = all
        .iter()
        .filter_map(|(k, e)| Some((k.strip_prefix(&prefix)?.to_string(), e["value"].clone())))
        .collect();
    let mut sources = all
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .map(|(_, e)| text(&e["source"]))
        .collect::<Vec<_>>();
    sources.dedup();
    (!inside.is_empty()).then(|| serde_json::json!({"value": inside, "source": sources.join(", ")}))
}

/// Where `key` is in the settings file: at the top, or under this folder.
fn place(home: &Path, key: &str, workspace: bool) -> Result<Vec<String>> {
    if !workspace {
        return Ok(path(key));
    }
    let cwd = std::env::current_dir()?;
    let user = file::read_user(home).map_err(anyhow::Error::msg)?;
    let folder =
        settings::workspace_key(&user, &cwd).unwrap_or_else(|| cwd.to_string_lossy().into_owned());
    let mut at = vec!["workspaces".to_string(), folder];
    at.extend(path(key));
    Ok(at)
}

fn path(key: &str) -> Vec<String> {
    key.split('.').map(str::to_string).collect()
}

fn text(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

fn line(key: Option<&str>, entry: &Value, origin: bool) -> String {
    let mut out = key.map(|k| format!("{k} = ")).unwrap_or_default();
    out.push_str(&text(&entry["value"]));
    if origin {
        out.push_str(&format!("  ({})", text(&entry["source"])));
    }
    out
}

fn unknown(key: &str) -> anyhow::Error {
    let near = resolved()
        .keys()
        .find(|k| k.contains(key) || crate::slash::rank(k, key).is_some())
        .map(|k| format!("; did you mean `{k}`?"))
        .unwrap_or_default();
    anyhow::anyhow!("unknown setting `{key}`{near} (see nyq config list)")
}

/// Check `key` against the settings schema: a key is known when a value for
/// it survives a round trip through [`Settings`]. With `value`, that exact
/// value must fit too.
fn known(key: &str, value: Option<&Value>) -> Result<()> {
    if path(key).iter().any(String::is_empty) {
        bail!("bad key");
    }
    // Optional settings serialize only when set, so try one of each type.
    let samples = [
        Value::from("x"),
        Value::from(true),
        Value::from(1),
        serde_json::json!(["x"]),
        serde_json::json!({"x": "x"}),
    ];
    let candidates: &[Value] = value.map_or(&samples[..], std::slice::from_ref);
    let mut last = None;
    for v in candidates {
        let mut s = Settings::default();
        match settings::apply_set(&mut s, &[format!("{key}={v}")]) {
            Ok(_) => {
                let after = serde_json::to_value(&s)?;
                let pointer = format!("/{}", path(key).join("/"));
                // Unknown keys land in `extra`; only these belong there.
                let root = &path(key)[0];
                let stray =
                    s.extra.contains_key(root) && !matches!(root.as_str(), "provider" | "models");
                if !stray && after.pointer(&pointer).is_some() {
                    return Ok(());
                }
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no such setting")))
}

fn parse(key: &str, raw: &str) -> Result<Value> {
    known(key, None).map_err(|_| unknown(key))?;
    let mut v = serde_json::from_str(raw).unwrap_or_else(|_| Value::from(raw));
    if let "on" | "off" = raw {
        let switch = Value::from(raw == "on");
        if known(key, Some(&v)).is_err() && known(key, Some(&switch)).is_ok() {
            v = switch;
        }
    }
    if key == "permission_mode" {
        let mode = crate::permissions::Mode::parse(&text(&v)).with_context(|| {
            format!("permission_mode must be ask, auto or full-access, not `{raw}`")
        })?;
        v = Value::from(mode.as_str());
    }
    known(key, Some(&v)).with_context(|| format!("`{raw}` does not fit {key}"))?;
    check_value(key, &v)?;
    if key == "theme" {
        crate::themes::check(&crate::config::home(), &text(&v))?;
    }
    Ok(v)
}

/// Values the schema cannot check: it stores these as any string or as extra
/// keys, and a bad one would quietly fall back to the default later.
fn check_value(key: &str, v: &Value) -> Result<()> {
    let one_of = |allowed: &[&str]| {
        if !v.as_str().is_some_and(|s| allowed.contains(&s)) {
            bail!("{key} must be {}, not `{}`", allowed.join(", "), text(v));
        }
        Ok(())
    };
    match key {
        "sandbox" => one_of(&["workspace-write", "read-only", "off"]),
        "ui_style" => one_of(&["classic", "fancy"]),
        "sound" => one_of(&["off", "on", "max"]),
        "provider" => match v.as_str() {
            Some(s) if !s.trim().is_empty() => Ok(()),
            _ => bail!("provider must be a provider's name, not `{}`", text(v)),
        },
        _ if key == "models" || key.starts_with("models.") => {
            let named = path(key).len() == 2 && v.as_str().is_some_and(|s| !s.trim().is_empty());
            if !named {
                bail!(
                    "use models.PROVIDER with a model id, e.g. nyq config set models.openai gpt-5"
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Why the value just saved (for this folder, with `workspace`) is not the
/// one in effect here, if so.
fn overriding(home: &Path, key: &str, workspace: bool) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let (s, _) = settings::load_layered(home, &cwd);
    settings::install(s);
    let source = text(&resolved().get(key)?["source"]);
    let fix = match source.as_str() {
        "user" | "default" => return None,
        "workspace" if workspace => return None,
        "workspace" => format!(" (nyq config unset --workspace {key} removes it)"),
        _ => String::new(),
    };
    Some(format!(
        "{source} sets {key} in this directory, which wins over your settings{fix}"
    ))
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

/// A completion script for `shell`: subcommands and flags at each level.
pub fn completion(shell: Shell) -> String {
    let mut root = crate::cli::Cli::command();
    root.build();
    let mut levels = Vec::new();
    collect(&root, "nyq", &mut levels);
    match shell {
        Shell::Bash => bash(&levels),
        // zsh runs the bash function through its compatibility layer.
        Shell::Zsh => format!(
            "autoload -U +X bashcompinit && bashcompinit\n{}",
            bash(&levels)
        ),
        Shell::Fish => fish(&levels),
    }
}

struct Level {
    /// The commands typed so far, e.g. `nyq session`.
    path: String,
    subcommands: Vec<(String, String)>,
    flags: Vec<Flag>,
    /// Words its own argument takes: setting keys, doctor areas.
    words: Vec<String>,
}

struct Flag {
    name: String,
    help: String,
    global: bool,
    /// The values it takes, when they are fixed.
    values: Vec<String>,
}

fn collect(cmd: &clap::Command, path: &str, out: &mut Vec<Level>) {
    let help = |s: Option<&clap::builder::StyledStr>| {
        let text = s.map(ToString::to_string).unwrap_or_default();
        text.lines().next().unwrap_or("").to_string()
    };
    let visible = || cmd.get_subcommands().filter(|c| !c.is_hide_set());
    out.push(Level {
        path: path.into(),
        subcommands: visible()
            .flat_map(|c| {
                std::iter::once(c.get_name())
                    .chain(c.get_visible_aliases())
                    .map(|n| (n.to_string(), help(c.get_about())))
                    .collect::<Vec<_>>()
            })
            .collect(),
        flags: cmd
            .get_arguments()
            .filter(|a| !a.is_hide_set())
            .filter_map(|a| {
                Some(Flag {
                    name: a.get_long()?.to_string(),
                    help: help(a.get_help()),
                    global: a.is_global_set(),
                    values: fixed(a),
                })
            })
            .collect(),
        words: match path {
            "nyq config get" | "nyq config set" | "nyq config unset" => keys(),
            _ => cmd.get_positionals().flat_map(fixed).collect(),
        },
    });
    // `help` mirrors the whole tree; completing its first level is enough.
    for c in visible().filter(|c| c.get_name() != "help") {
        collect(c, &format!("{path} {}", c.get_name()), out);
    }
}

/// The fixed values of an argument; a switch has none.
fn fixed(arg: &clap::Arg) -> Vec<String> {
    if !arg.get_action().takes_values() {
        return Vec::new();
    }
    let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect();
    match arg.get_id().as_str() {
        "permission_mode" => return words(&["ask", "auto", "full-access"]),
        "effort" => return words(&["auto", "none", "low", "medium", "high", "xhigh", "max"]),
        _ => {}
    }
    arg.get_possible_values()
        .iter()
        .filter(|v| !v.is_hide_set())
        .map(|v| v.get_name().to_string())
        .collect()
}

/// Every setting that `nyq config set` takes.
fn keys() -> Vec<String> {
    let mut keys: Vec<String> =
        settings::flat(&serde_json::to_value(Settings::default()).unwrap_or_default())
            .into_iter()
            .map(|(key, _)| key)
            .collect();
    let single = |k: &&str| !keys.iter().any(|have| have.split('.').next() == Some(k));
    let more: Vec<String> = settings::schema::KEYS
        .iter()
        .map(|(key, ..)| *key)
        .filter(single)
        .filter(|key| known(key, None).is_ok())
        .map(str::to_string)
        .collect();
    keys.extend(more);
    keys.sort();
    keys
}

/// Setting keys with fixed values, and those.
fn key_values() -> Vec<(String, String)> {
    keys()
        .into_iter()
        .map(|key| (settings::schema::values(&key).join(" "), key))
        .filter(|(values, _)| !values.is_empty())
        .map(|(values, key)| (key, values))
        .collect()
}

fn bash(levels: &[Level]) -> String {
    let mut cases = String::new();
    for l in levels {
        let words: Vec<String> = l
            .subcommands
            .iter()
            .map(|(n, _)| n.clone())
            .chain(l.words.iter().cloned())
            .chain(l.flags.iter().map(|f| format!("--{}", f.name)))
            .collect();
        cases.push_str(&format!(
            "        \"{}\") words=\"{}\" ;;\n",
            l.path,
            words.join(" ")
        ));
    }
    let mut values: std::collections::BTreeMap<String, String> = levels
        .iter()
        .flat_map(|l| &l.flags)
        .filter(|f| !f.values.is_empty())
        .map(|f| (format!("--{}", f.name), f.values.join(" ")))
        .collect();
    values.extend(
        key_values()
            .into_iter()
            .map(|(k, v)| (format!("set {k}"), v)),
    );
    let values: String = values
        .iter()
        .map(|(after, words)| match after.strip_prefix("set ") {
            Some(key) => format!("        \"nyq config set {key}\") words=\"{words}\" ;;\n"),
            None => format!("        *\" {after}\") words=\"{words}\" ;;\n"),
        })
        .collect();
    let paths: Vec<&str> = levels.iter().map(|l| l.path.as_str()).collect();
    format!(
        r#"_nyq() {{
    local cur="${{COMP_WORDS[COMP_CWORD]}}" at="nyq" words="" i
    local known="|{known}|"
    for ((i = 1; i < COMP_CWORD; i++)); do
        case "$known" in *"|$at ${{COMP_WORDS[i]}}|"*) at="$at ${{COMP_WORDS[i]}}" ;; esac
    done
    case "$at" in
{cases}    esac
    case "$at ${{COMP_WORDS[COMP_CWORD-1]}}" in
{values}    esac
    COMPREPLY=($(compgen -W "$words" -- "$cur"))
}}
complete -o default -F _nyq nyq
"#,
        known = paths.join("|"),
    )
}

fn fish(levels: &[Level]) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
    let mut out = String::new();
    for l in levels {
        // Offered once every command of this level was typed and none below.
        let mut when: Vec<String> = l
            .path
            .split(' ')
            .skip(1)
            .map(|c| format!("__fish_seen_subcommand_from {c}"))
            .collect();
        if !l.subcommands.is_empty() {
            let names: Vec<&str> = l.subcommands.iter().map(|(n, _)| n.as_str()).collect();
            when.push(format!(
                "not __fish_seen_subcommand_from {}",
                names.join(" ")
            ));
        }
        let when = if when.is_empty() {
            String::new()
        } else {
            format!(" -n {}", quote(&when.join("; and ")))
        };
        for (name, help) in &l.subcommands {
            out.push_str(&format!(
                "complete -c nyq -f{when} -a {name} -d {}\n",
                quote(help)
            ));
        }
        if !l.words.is_empty() {
            let words = quote(&l.words.join(" "));
            out.push_str(&format!("complete -c nyq -f{when} -a {words}\n"));
        }
        // Global flags work everywhere, so the first level covers them.
        let root = l.path == "nyq";
        for f in l.flags.iter().filter(|f| root || !f.global) {
            let when = if f.global { "" } else { when.as_str() };
            let values = match f.values.join(" ") {
                v if v.is_empty() => v,
                v => format!(" -x -a {}", quote(&v)),
            };
            out.push_str(&format!(
                "complete -c nyq{when} -l {}{values} -d {}
",
                f.name,
                quote(&f.help)
            ));
        }
    }
    for (key, values) in key_values() {
        let when =
            format!("__fish_seen_subcommand_from set; and __fish_seen_subcommand_from {key}");
        out.push_str(&format!(
            "complete -c nyq -f -n {} -a {}\n",
            quote(&when),
            quote(&values)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_checks_keys_and_values() {
        assert_eq!(parse("theme", "dark").unwrap(), "dark");
        assert_eq!(parse("sandbox", "read-only").unwrap(), "read-only");
        assert_eq!(parse("models.openai", "gpt-5.1").unwrap(), "gpt-5.1");
        for (key, bad) in [
            ("sandbox", "readonly"),
            ("ui_style", "plain"),
            ("provider", "123"),
            ("models.gpt-5.1.context", "5"),
        ] {
            assert!(parse(key, bad).is_err(), "{key} = {bad}");
        }
        assert_eq!(parse("fast_mode", "true").unwrap(), true);
        // Optional settings are not in the default dump but are settable.
        assert_eq!(parse("max_agent_steps", "20").unwrap(), 20);
        assert_eq!(parse("statusline.model", "false").unwrap(), false);
        // `full-access` is stored under its older name.
        assert_eq!(parse("permission_mode", "full-access").unwrap(), "yolo");
        assert!(parse("permission_mode", "never").is_err());
        assert!(parse("fast_mode", "maybe").is_err());
        assert!(parse("no_such_key", "1").is_err());
        assert!(parse("statusline.nope", "true").is_err());
        assert_eq!(parse("provider", "openai").unwrap(), "openai");
    }

    #[test]
    fn switches_take_on_and_off() {
        assert_eq!(parse("fast_mode", "on").unwrap(), true);
        assert_eq!(parse("statusline.model", "off").unwrap(), false);
        // Here they are words of their own.
        assert_eq!(parse("sound", "on").unwrap(), "on");
        assert!(parse("auto_compact", "on").is_err());
    }

    #[test]
    fn variables_show_over_saved_values() {
        let vars = [
            ("NYQ_THEME", "light"),
            ("NYQ_MAX_OUTPUT_TOKENS", "9000"),
            ("NYQ_AUTO_COMPACT", "70%"),
            ("NYQ_AUTO_UPGRADE", "1"),
            ("NYQ_SOUND", "loud"),
        ];
        let mut all = serde_json::Map::new();
        env_values(&mut all, |name| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, v)| v.to_string())
        });
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!(all["theme"]["source"], "env:NYQ_THEME");
        assert_eq!(all["auto_compact"]["value"], 70);
        assert_eq!(all["max_output_tokens"]["value"], 9000);
    }

    #[test]
    fn every_listed_setting_can_be_named() {
        for key in keys() {
            assert!(known(&key, None).is_ok(), "{key}");
        }
        assert!(keys().contains(&"statusline.model".to_string()));
        assert!(keys().contains(&"max_agent_steps".to_string()));
    }

    #[test]
    fn set_and_unset_edit_the_user_file() {
        let home = tempfile::tempdir().unwrap();
        file::write_changes(home.path(), &[(path("theme"), Some(Value::from("dark")))]).unwrap();
        let read = || file::read_user(home.path()).unwrap();
        assert_eq!(read()["theme"], "dark");
        file::write_changes(home.path(), &[(path("theme"), None)]).unwrap();
        assert!(!read().contains_key("theme"));
    }

    #[test]
    fn completions_cover_nested_commands() {
        let bash = completion(Shell::Bash);
        assert!(bash.contains("\"nyq session\") words=\"recover"), "{bash}");
        assert!(bash.contains("--permission-mode"));
        assert!(
            bash.contains("*\" --sandbox\") words=\"off read-only workspace-write"),
            "{bash}"
        );
        assert!(bash.contains("\"nyq config set ui_style\") words=\"classic fancy\""));
        assert!(bash.contains("\"nyq config get\") words=\"acp.allow"));
        let fish = completion(Shell::Fish);
        assert!(fish.contains("__fish_seen_subcommand_from ui_style' -a 'classic fancy'"));
        assert!(fish.contains("-a completion"), "{fish}");
        assert!(completion(Shell::Zsh).starts_with("autoload"));
    }
}
