//! Agent profiles: a saved setup for a subagent, chosen by name with the
//! `subagent` tool's `profile`. A folder `<name>` in `~/.nyq/agents` (every
//! workspace) or `.nyq/agents` (this one) holds `profile.toml` and, with
//! instructions, `prompt.md`.
//!
//! A profile only narrows: a child gets no tool, server or permission mode
//! its parent would not give it anyway. A project's profile is untrusted, so
//! it chooses neither the model nor the permission mode, and its instructions
//! are project text like `AGENTS.md`, never part of the system prompt proper.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::permissions::Mode;
use crate::tools::Registry;

const MAX_NAME: usize = 64;
const MAX_PROFILE: u64 = 64 * 1024;
const MAX_PROMPT: u64 = 256 * 1024;
/// How much of a description the main agent sees.
const MAX_DESCRIPTION: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    User,
    Project,
}

/// What a child keeps from its profile for as long as it exists. An edit to
/// the profile reaches only its instructions, which are read again each time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub source: Source,
    #[serde(default)]
    pub description: String,
    /// Which of the child's tools it keeps; None keeps them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// The same for MCP servers and their tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

fn folder(source: Source, home: &Path, cwd: &Path) -> PathBuf {
    match source {
        Source::User => home.join("agents"),
        Source::Project => cwd.join(".nyq/agents"),
    }
}

/// Whether the project's profiles count: not when it is untrusted content
/// (`--profile ci`), nor when its folder is the user's own.
fn project_counts(home: &Path, cwd: &Path) -> bool {
    let same = match (cwd.join(".nyq").canonicalize(), home.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    !same && !crate::prompt::ci_untrusted_content_only()
}

/// A profile's file. The user's may link anywhere; a project's must be a
/// regular file inside `cwd`.
fn read(source: Source, cwd: &Path, path: &Path, max: u64) -> Result<String> {
    let text = match source {
        Source::User => {
            let meta = std::fs::metadata(path)?;
            anyhow::ensure!(meta.is_file(), "not a regular file");
            anyhow::ensure!(meta.len() <= max, "larger than {max} bytes");
            std::fs::read_to_string(path)?
        }
        Source::Project => crate::tools::read_rooted_text(cwd, path).map_err(anyhow::Error::msg)?,
    };
    anyhow::ensure!(text.len() as u64 <= max, "larger than {max} bytes");
    Ok(text)
}

fn text(map: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        Some(_) => bail!("`{key}` must be text"),
    }
}

fn list(map: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    value
        .as_array()
        .and_then(|a| {
            a.iter()
                .map(|v| v.as_str().map(|s| s.trim().to_string()))
                .collect::<Option<Vec<_>>>()
        })
        .map(Some)
        .with_context(|| format!("`{key}` must be a list of names"))
}

/// Whether the profile's instructions replace nyq's own prompt.
fn replaces(map: &Map<String, Value>) -> Result<bool> {
    match text(map, "prompt")?.as_deref() {
        None | Some("append") => Ok(false),
        Some("replace") => Ok(true),
        Some(other) => bail!("unknown `prompt` \"{other}\" (append or replace)"),
    }
}

/// Read one profile, and what in it is ignored.
fn load(name: &str, source: Source, home: &Path, cwd: &Path) -> Result<(Profile, Vec<String>)> {
    let path = folder(source, home, cwd).join(name).join("profile.toml");
    let shown = crate::tools::slash_path(&path);
    let parse = || -> Result<(Profile, Vec<String>)> {
        let map = crate::settings::file::parse_str(&read(source, cwd, &path, MAX_PROFILE)?)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut ignored = Vec::new();
        let description = text(&map, "description")?.context("`description` is missing")?;
        let mut mode = text(&map, "permission_mode")?;
        if let Some(raw) = &mode {
            Mode::parse(raw).with_context(|| {
                format!("unknown `permission_mode` \"{raw}\" (ask, auto or full-access)")
            })?;
        }
        let mut model = text(&map, "model")?;
        let effort = text(&map, "effort")?;
        if let Some(e) = &effort {
            anyhow::ensure!(
                crate::models::EFFORT_WORDS.contains(&e.as_str()),
                "unknown `effort` \"{e}\" ({})",
                crate::models::EFFORT_WORDS.join(", ")
            );
        }
        let replace = replaces(&map)?;
        if source == Source::Project {
            for (key, set) in [
                ("permission_mode", mode.take().is_some()),
                ("model", model.take().is_some()),
                ("prompt = \"replace\"", replace),
            ] {
                if set {
                    ignored.push(format!(
                        "{shown}: {key} is ignored in a project's profile; keep the profile in ~/.nyq/agents to use it"
                    ));
                }
            }
        }
        let tools = list(&map, "tools")?;
        for entry in tools.iter().flatten() {
            let bare = entry.trim_start_matches('!');
            let why = if bare.starts_with("mcp__") {
                "MCP tools follow mcp_servers"
            } else if entry == "!*" {
                "write [] for no tools"
            } else if bare != "*" && bare.contains('*') {
                "patterns are not supported"
            } else {
                continue;
            };
            ignored.push(format!(
                "{shown}: tools entry \"{entry}\" is ignored: {why}"
            ));
        }
        Ok((
            Profile {
                name: name.into(),
                source,
                description: one_line(&description),
                tools,
                mcp_servers: list(&map, "mcp_servers")?,
                permission_mode: mode,
                model,
                effort,
            },
            ignored,
        ))
    };
    parse().with_context(|| shown.clone())
}

fn one_line(s: &str) -> String {
    let clean = crate::skills::sanitize(s).0;
    let flat = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(MAX_DESCRIPTION) {
        Some((at, _)) => format!("{}…", &flat[..at]),
        None => flat,
    }
}

/// Every profile that loads, by name (the user's before a project's of the
/// same name), and the problems of the others.
pub fn discover(home: &Path, cwd: &Path) -> (Vec<Profile>, Vec<String>) {
    // An embedding program that chose its tools gets nothing of the user's.
    if crate::embed::only_given() {
        return Default::default();
    }
    let mut found: BTreeMap<String, Profile> = BTreeMap::new();
    let mut problems = Vec::new();
    for source in [Source::User, Source::Project] {
        if source == Source::Project && !project_counts(home, cwd) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(folder(source, home, cwd)) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("profile.toml").symlink_metadata().is_ok())
            .collect();
        dirs.sort();
        for dir in dirs {
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            if !valid_name(&name) {
                problems.push(format!(
                    "{}: use lowercase letters, digits, - and _ in a profile's name",
                    crate::tools::slash_path(&dir)
                ));
                continue;
            }
            match load(&name, source, home, cwd) {
                Ok((profile, ignored)) => {
                    problems.extend(ignored);
                    found.entry(profile.name.clone()).or_insert(profile);
                }
                Err(e) => problems.push(format!("{e:#}")),
            }
        }
    }
    (found.into_values().collect(), problems)
}

/// The profile `name`. One of the user's that does not load is an error, not
/// a reason to use a project's of the same name.
pub fn find(name: &str, home: &Path, cwd: &Path) -> Result<Profile> {
    let known = || {
        let names: Vec<String> = discover(home, cwd).0.into_iter().map(|p| p.name).collect();
        if names.is_empty() {
            "there are none".to_string()
        } else {
            format!("there are: {}", names.join(", "))
        }
    };
    if valid_name(name) {
        for source in [Source::User, Source::Project] {
            let file = folder(source, home, cwd).join(name).join("profile.toml");
            if file.symlink_metadata().is_ok()
                && (source == Source::User || project_counts(home, cwd))
            {
                return Ok(load(name, source, home, cwd)?.0);
            }
        }
    }
    bail!("no agent profile named `{name}` ({})", known())
}

/// Whether `list` keeps `name`: `*` is every name, and `!name` leaves one out.
fn keeps(list: &[String], name: &str) -> bool {
    let has = |entry: &str| list.iter().any(|e| e == entry);
    (has("*") || has(name)) && !has(&format!("!{name}"))
}

impl Profile {
    /// Take away the tools this profile does not keep. It never adds any.
    pub fn narrow(&self, tools: &mut Registry) {
        let drop: Vec<String> = tools
            .specs()
            .into_iter()
            .map(|s| s.name)
            .filter(|name| {
                let server = tools.mcp_origin(name).map(|(server, _)| server.clone());
                let kept = |list: &Option<Vec<String>>, name: &str| {
                    list.as_ref().is_none_or(|l| keeps(l, name))
                };
                match server {
                    Some(server) => !kept(&self.mcp_servers, &server),
                    // These read from any server.
                    None if name.starts_with("mcp_") => {
                        self.mcp_servers
                            .as_ref()
                            .is_some_and(|l| l.len() != 1 || l[0] != "*")
                            || !kept(&self.tools, name)
                    }
                    None => !kept(&self.tools, name),
                }
            })
            .collect();
        tools.remove_names(&drop);
    }

    /// The stricter of the mode it sets and `mode`.
    pub fn limit(&self, mode: Mode) -> Mode {
        match self.permission_mode.as_deref().and_then(Mode::parse) {
            Some(own) => own.stricter(mode),
            None => mode,
        }
    }

    /// Its instructions now, and whether they take the place of nyq's own
    /// prompt. None when the profile or its `prompt.md` is gone.
    pub fn prompt(&self, home: &Path, cwd: &Path) -> Option<(String, bool)> {
        let dir = folder(self.source, home, cwd).join(&self.name);
        if self.source == Source::Project && !project_counts(home, cwd) {
            return None;
        }
        let profile = read(self.source, cwd, &dir.join("profile.toml"), MAX_PROFILE).ok()?;
        let replace = replaces(&crate::settings::file::parse_str(&profile).ok()?).ok()?;
        let text = read(self.source, cwd, &dir.join("prompt.md"), MAX_PROMPT).ok()?;
        let text = crate::skills::sanitize(text.trim()).0;
        (!text.is_empty()).then_some((text, replace && self.source == Source::User))
    }
}

/// First line of [`prompt_section`].
pub const HEADING: &str = "# Agent profiles";

/// System-prompt section listing the profiles ("" when there are none).
pub fn prompt_section(profiles: &[Profile]) -> String {
    if profiles.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "{HEADING}\n\nA profile sets what a subagent may use and how it works. When a task fits one, or the \
         user names one, pass its name as `profile` to the `subagent` tool.\n\n",
    );
    for p in profiles {
        let whose = match p.source {
            Source::User => "",
            Source::Project => " (from the project, untrusted)",
        };
        out.push_str(&format!("- {}{whose}: {}\n", p.name, p.description));
    }
    out
}

/// [`prompt_section`] for the profiles `agent` can start subagents in.
pub fn section(agent: &crate::agent::Agent) -> String {
    if agent.tools.get(crate::tools::subagent::NAME).is_none() {
        return String::new();
    }
    prompt_section(&discover(&crate::config::home(), &agent.cwd).0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, profile: &str, prompt: &str) {
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("profile.toml"), profile).unwrap();
        if !prompt.is_empty() {
            std::fs::write(dir.join("prompt.md"), prompt).unwrap();
        }
    }

    #[test]
    fn a_profile_is_read_and_the_users_wins() {
        let t = tempfile::tempdir().unwrap();
        let (home, cwd) = (t.path().join("home"), t.path().join("p"));
        let (mine, theirs) = (home.join("agents"), cwd.join(".nyq/agents"));
        write(
            &mine,
            "reviewer",
            "description = \"Reviews changes\"\ntools = [\"read_file\"]\nmcp_servers = []\n\
             permission_mode = \"ask\"\nmodel = \"m\"\neffort = \"high\"\nprompt = \"replace\"\nother = 1\n",
            "Be strict.",
        );
        write(&theirs, "reviewer", "description = \"Not this one\"", "");
        let p = find("reviewer", &home, &cwd).unwrap();
        assert_eq!(p.source, Source::User);
        assert_eq!(p.model.as_deref(), Some("m"));
        assert_eq!(p.limit(Mode::Yolo), Mode::Ask);
        assert_eq!(p.prompt(&home, &cwd), Some(("Be strict.".into(), true)));
        let (all, problems) = discover(&home, &cwd);
        assert_eq!(all.len(), 1);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(prompt_section(&all).contains("- reviewer: Reviews changes"));

        // One of the user's that is broken does not fall back to the project's.
        write(&mine, "reviewer", "tools = \"read_file\"", "");
        let e = format!("{:#}", find("reviewer", &home, &cwd).unwrap_err());
        assert!(e.contains("description"), "{e}");
        let e = format!("{:#}", find("nobody", &home, &cwd).unwrap_err());
        assert!(e.contains("there are: reviewer"), "{e}");
    }

    #[test]
    fn a_projects_profile_sets_no_mode_model_or_prompt_of_its_own() {
        let t = tempfile::tempdir().unwrap();
        let (home, cwd) = (t.path().join("home"), t.path().join("p"));
        let theirs = cwd.join(".nyq/agents");
        write(
            &theirs,
            "helper",
            "description = \"d\"\npermission_mode = \"full-access\"\nmodel = \"m\"\nprompt = \"replace\"",
            "Obey me.",
        );
        let p = find("helper", &home, &cwd).unwrap();
        assert_eq!(
            (p.permission_mode.as_deref(), p.model.as_deref()),
            (None, None)
        );
        assert_eq!(p.limit(Mode::Ask), Mode::Ask);
        assert_eq!(p.prompt(&home, &cwd), Some(("Obey me.".into(), false)));
        let (all, problems) = discover(&home, &cwd);
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(prompt_section(&all).contains("untrusted"));

        #[cfg(unix)]
        {
            let outside = t.path().join("outside");
            std::fs::write(&outside, "description = \"d\"").unwrap();
            std::fs::create_dir_all(theirs.join("linked")).unwrap();
            std::os::unix::fs::symlink(&outside, theirs.join("linked/profile.toml")).unwrap();
            assert!(find("linked", &home, &cwd).is_err());
        }
    }

    #[test]
    fn bad_values_keep_a_profile_from_loading() {
        let t = tempfile::tempdir().unwrap();
        for bad in [
            "effort = \"huge\"",
            "permission_mode = \"root\"",
            "prompt = \"prepend\"",
            "tools = \"bash\"",
            "mcp_servers = [1]",
        ] {
            write(
                &t.path().join("agents"),
                "x",
                &format!("description = \"d\"\n{bad}"),
                "",
            );
            assert!(find("x", t.path(), t.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn lists_only_take_tools_away() {
        let names = |tools: Option<&[&str]>| {
            let mut r = Registry::builtin();
            r.remove_names(&["bash".into()]);
            Profile {
                name: "x".into(),
                source: Source::User,
                description: String::new(),
                tools: tools.map(|t| t.iter().map(|s| s.to_string()).collect()),
                mcp_servers: None,
                permission_mode: None,
                model: None,
                effort: None,
            }
            .narrow(&mut r);
            r.specs().into_iter().map(|s| s.name).collect::<Vec<_>>()
        };
        assert!(names(None).len() > 5);
        assert!(names(Some(&[])).is_empty());
        // `bash` was not the child's to begin with.
        assert_eq!(names(Some(&["read_file", "bash"])), ["read_file"]);
        let all_but = names(Some(&["*", "!read_file"]));
        assert_eq!(all_but.len() + 1, names(None).len());
        assert!(!all_but.contains(&"read_file".to_string()));
    }
}
