//! `nyq config` (settings from the shell) and `nyq completion`.

use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Subcommand, ValueEnum};
use serde_json::Value;

use crate::settings::{self, file, Settings};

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
    },
    /// Save a setting in your settings file.
    Set {
        key: String,
        /// Parsed as JSON; anything else is a string.
        value: String,
    },
    /// Remove a setting from your settings file, going back to the default.
    Unset { key: String },
    /// Print the path of your settings file.
    Path,
}

pub fn run(home: &Path, action: Option<ConfigCommand>) -> Result<()> {
    match action.unwrap_or(ConfigCommand::List {
        show_origin: false,
        json: false,
    }) {
        ConfigCommand::List { show_origin, json } => {
            let all = resolved();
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
        } => {
            let all = resolved();
            match all.get(&key) {
                Some(entry) if json && show_origin => println!("{entry}"),
                Some(entry) if json => println!("{}", entry["value"]),
                Some(entry) => println!("{}", line(None, entry, show_origin)),
                // Optional settings are absent until they are set.
                None if known(&key, None).is_ok() => bail!("{key} is not set"),
                None => return Err(unknown(&key)),
            }
        }
        ConfigCommand::Set { key, value } => {
            let v = parse(&key, &value)?;
            file::write_changes(home, &[(path(&key), Some(v.clone()))])?;
            println!("{key} = {}", text(&v));
            if let Some(entry) = overriding(home, &key) {
                eprintln!("note: {entry}");
            }
        }
        ConfigCommand::Unset { key } => {
            known(&key, None).map_err(|_| unknown(&key))?;
            file::write_changes(home, &[(path(&key), None)])?;
            println!("{key} unset");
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

fn resolved() -> serde_json::Map<String, Value> {
    settings::dump_config()["settings"]
        .as_object()
        .cloned()
        .unwrap_or_default()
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

/// Why the value just saved is not the one in effect here, if so.
fn overriding(home: &Path, key: &str) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let (s, _) = settings::load_layered(home, &cwd);
    settings::install(s);
    let source = text(&resolved().get(key)?["source"]);
    (!matches!(source.as_str(), "user" | "default"))
        .then(|| format!("{source} sets {key} in this directory, which wins over your settings"))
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
}

struct Flag {
    name: String,
    help: String,
    global: bool,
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
                })
            })
            .collect(),
    });
    // `help` mirrors the whole tree; completing its first level is enough.
    for c in visible().filter(|c| c.get_name() != "help") {
        collect(c, &format!("{path} {}", c.get_name()), out);
    }
}

fn bash(levels: &[Level]) -> String {
    let mut cases = String::new();
    for l in levels {
        let words: Vec<String> = l
            .subcommands
            .iter()
            .map(|(n, _)| n.clone())
            .chain(l.flags.iter().map(|f| format!("--{}", f.name)))
            .collect();
        cases.push_str(&format!(
            "        \"{}\") words=\"{}\" ;;\n",
            l.path,
            words.join(" ")
        ));
    }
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
        // Global flags work everywhere, so the first level covers them.
        let root = l.path == "nyq";
        for f in l.flags.iter().filter(|f| root || !f.global) {
            let when = if f.global { "" } else { when.as_str() };
            out.push_str(&format!(
                "complete -c nyq{when} -l {} -d {}
",
                f.name,
                quote(&f.help)
            ));
        }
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
        let fish = completion(Shell::Fish);
        assert!(fish.contains("-a completion"), "{fish}");
        assert!(completion(Shell::Zsh).starts_with("autoload"));
    }
}
