//! Named themes: the ones nyq ships and the files in `~/.nyq/themes`, plus
//! `nyq theme`. A theme gives the UI's role colors for a dark background, a
//! light one, or both; `ui::theme` puts them on screen.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use nu_ansi_term::Color;
use serde_json::{json, Value};

use crate::ui::theme::{parse as parse_mode, Theme, ROLES};

/// Role colors in `ROLES` order; None keeps nyq's own color.
pub type Colors = [Option<Color>; ROLES.len()];

/// A theme's colors for each background it supports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Named {
    pub dark: Option<Colors>,
    pub light: Option<Colors>,
}

/// Name, then the dark and the light colors in `ROLES` order: bright, mid,
/// gray, faint, red, yellow, green, blue, magenta, orange.
type Builtin = (&'static str, [u32; ROLES.len()], [u32; ROLES.len()]);
#[rustfmt::skip]
const BUILTIN: [Builtin; 4] = [
    ("dusk",
     [0xE6E1F2, 0xC9C3DB, 0x9891B0, 0x5F5878, 0xE8788A, 0xE3B96B, 0x8CC9A1, 0x8FA8F0, 0xC79BEB, 0xE89A73],
     [0x2B2440, 0x443C5E, 0x6F678A, 0xB0A9C4, 0xB3263F, 0x7D5600, 0x226B42, 0x3B53B8, 0x7A35AD, 0x9E4A1C]),
    ("harbor",
     [0xE0EBF0, 0xBFD0D9, 0x86A0AD, 0x4A616D, 0xEB7F78, 0xDDBE72, 0x7FC8A9, 0x58B9D9, 0xB3A1E6, 0xE59F6C],
     [0x12303D, 0x2F4C59, 0x5C7682, 0xA2B7C1, 0xB02E2B, 0x735B00, 0x14694C, 0x00678A, 0x6446A8, 0x994D12]),
    ("ink",
     [0xF2F2F0, 0xCFCFCC, 0x979794, 0x5C5C5A, 0xE0726C, 0xD1B25F, 0x93BD7C, 0xB8C4D6, 0xBFA9CC, 0xD19A74],
     [0x1B1B1A, 0x3B3B39, 0x6A6A67, 0xADADA9, 0xA82A25, 0x6E5800, 0x376B1F, 0x34475F, 0x664577, 0x8A4B20]),
    ("moss",
     [0xE5EBDC, 0xC7D1BA, 0x93A083, 0x576349, 0xE27F6D, 0xD9BD5E, 0x9CCB6B, 0x7DC4B0, 0xC7A6D6, 0xDE9D62],
     [0x232B18, 0x414B34, 0x68735A, 0xABB59D, 0xA6321F, 0x6B5A00, 0x3C6B12, 0x176655, 0x74448C, 0x8F4F10]),
];

/// Where each role's color is looked up, best first: nyq's own name, then
/// VS Code's.
const KEYS: [&[&str]; ROLES.len()] = [
    &["bright", "editor.foreground", "foreground"],
    &["mid", "editor.foreground", "foreground"],
    &["gray", "descriptionForeground"],
    &["faint", "editorLineNumber.foreground"],
    &["red", "terminal.ansiRed", "errorForeground"],
    &["yellow", "terminal.ansiYellow", "editorWarning.foreground"],
    &["green", "terminal.ansiGreen"],
    &["blue", "terminal.ansiBlue", "textLink.foreground"],
    &["magenta", "terminal.ansiMagenta"],
    &["orange"],
];
/// Roles that VS Code's code colors can fill: role and token scope.
const SYNTAX: [(&str, &str); 3] = [
    ("gray", "comment"),
    ("magenta", "keyword"),
    ("orange", "constant.numeric"),
];
const MAX_BYTES: u64 = 1024 * 1024;

pub fn dir(home: &Path) -> PathBuf {
    home.join("themes")
}

/// Names become file names, so nothing that could leave the themes folder.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn builtin(name: &str) -> Option<Named> {
    let rgb = |c: &[u32; ROLES.len()]| {
        c.map(|v| Some(Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)))
    };
    BUILTIN.iter().find_map(|(family, dark, light)| {
        let variant = name.strip_prefix(family)?;
        let (d, l) = (Some(rgb(dark)), Some(rgb(light)));
        match variant {
            "" => Some(Named { dark: d, light: l }),
            "-dark" => Some(Named {
                dark: d,
                light: None,
            }),
            "-light" => Some(Named {
                dark: None,
                light: l,
            }),
            _ => None,
        }
    })
}

/// The theme called `name`: `NAME.json` in the themes folder, `NAME-dark.json`
/// and `NAME-light.json` as a pair, or a built-in one.
pub fn load(home: &Path, name: &str) -> Result<Named> {
    if !valid_name(name) {
        bail!("bad theme name `{name}`");
    }
    let file = |suffix: &str| dir(home).join(format!("{name}{suffix}.json"));
    let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if exists(&file("")) {
        return read(&file(""));
    }
    let (dark, light) = (file("-dark"), file("-light"));
    if exists(&dark) && exists(&light) {
        let (d, l) = (read(&dark)?, read(&light)?);
        return Ok(Named {
            dark: d.dark.or(d.light),
            light: l.light.or(l.dark),
        });
    }
    builtin(name).with_context(|| {
        format!(
            "no theme `{name}` (have {}; add yours as {})",
            names(home).join(", "),
            file("").display()
        )
    })
}

/// Read one theme file.
pub fn read(path: &Path) -> Result<Named> {
    let load = || -> Result<Named> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            bail!("not a regular file under 1 MB");
        }
        parse(&std::fs::read_to_string(path)?)
    };
    load().with_context(|| format!("theme file {}", path.display()))
}

fn parse(text: &str) -> Result<Named> {
    let v: Value = serde_json::from_str(&strip_jsonc(text)).context("not valid JSON")?;
    let mode = match v["type"].as_str().or(v["uiTheme"].as_str()) {
        None | Some("dark" | "hc" | "hcDark" | "vs-dark" | "hc-black") => Theme::Dark,
        Some("light" | "hcLight" | "vs" | "hc-light") => Theme::Light,
        Some(other) => bail!("type must be \"dark\" or \"light\", not `{other}`"),
    };
    let mut colors: Colors = [None; ROLES.len()];
    for (i, keys) in KEYS.iter().enumerate() {
        let role = ROLES[i].0;
        let named = |k: &&str| {
            let value = &v["colors"][*k];
            (!value.is_null()).then(|| (format!("colors.{k}"), value))
        };
        // nyq's own name wins, then code colors, then VS Code's UI colors.
        let found = named(&keys[0])
            .or_else(|| {
                let (_, scope) = SYNTAX.iter().find(|s| s.0 == role)?;
                Some((format!("tokenColors {scope}"), token(&v, scope)?))
            })
            .or_else(|| keys[1..].iter().find_map(named));
        if let Some((at, value)) = found {
            colors[i] =
                Some(color(value).with_context(|| format!("{at}: expected a color, got {value}"))?);
        }
    }
    if colors.iter().all(Option::is_none) {
        bail!("no colors nyq can use (expected `colors` with names such as `blue` or `terminal.ansiBlue`)");
    }
    Ok(match mode {
        Theme::Dark => Named {
            dark: Some(colors),
            light: None,
        },
        Theme::Light => Named {
            dark: None,
            light: Some(colors),
        },
    })
}

/// The VS Code token color whose scope is `scope` or the closest below it.
fn token<'a>(v: &'a Value, scope: &str) -> Option<&'a Value> {
    v["tokenColors"]
        .as_array()?
        .iter()
        .filter_map(|rule| {
            let scopes: Vec<&str> = match &rule["scope"] {
                Value::String(s) => s.split(',').collect(),
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                _ => return None,
            };
            let best = scopes
                .iter()
                .map(|s| s.trim())
                .filter(|s| {
                    s.strip_prefix(scope)
                        .is_some_and(|r| r.is_empty() || r.starts_with('.'))
                })
                .map(str::len)
                .min()?;
            let c = &rule["settings"]["foreground"];
            (!c.is_null()).then_some((best, c))
        })
        .min_by_key(|(len, _)| *len)
        .map(|(_, c)| c)
}

/// `#rgb`, `#rrggbb`, `#rrggbbaa` (alpha ignored) or a color index 0-255.
fn color(v: &Value) -> Option<Color> {
    let Some(hex) = v.as_str().and_then(|s| s.trim().strip_prefix('#')) else {
        return crate::ui::theme::parse_color(v);
    };
    if !hex.is_ascii() {
        return None;
    }
    let hex = match hex.len() {
        3 | 4 => hex[..3].chars().flat_map(|c| [c, c]).collect(),
        8 => hex[..6].to_string(),
        _ => hex.to_string(),
    };
    crate::ui::theme::parse_color(&Value::from(format!("#{hex}")))
}

/// VS Code themes may have comments and trailing commas; JSON may not.
fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => while chars.next_if(|c| *c != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            ('}' | ']', _) => {
                let end = out.trim_end().len();
                if out[..end].ends_with(',') {
                    out.truncate(end - 1);
                }
                out.push(c);
            }
            _ => {
                in_string = c == '"';
                out.push(c);
            }
        }
    }
    out
}

/// One theme `list` offers.
pub struct Entry {
    pub name: String,
    /// Shown beside the name: "built-in", or where the file is.
    pub source: String,
    pub theme: Result<Named>,
}

/// The built-in themes, then the ones in the themes folder. A `-dark` and
/// `-light` pair is one entry.
pub fn list(home: &Path) -> Vec<Entry> {
    let mut stems: Vec<String> = std::fs::read_dir(dir(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".json")?.to_string()))
        .filter(|stem| !stem.starts_with('.'))
        .collect();
    stems.sort();
    let paired = |stem: &str| {
        let family = stem
            .strip_suffix("-dark")
            .or_else(|| stem.strip_suffix("-light"))?;
        let has = |suffix| stems.contains(&format!("{family}{suffix}"));
        (has("-dark") && has("-light")).then(|| family.to_string())
    };
    let mut user: Vec<String> = stems
        .iter()
        .map(|s| paired(s).unwrap_or_else(|| s.clone()))
        .collect();
    user.sort();
    user.dedup();
    BUILTIN
        .iter()
        .map(|b| b.0.to_string())
        .filter(|name| !user.contains(name))
        .map(|name| Entry {
            source: "built-in".into(),
            theme: load(home, &name),
            name,
        })
        .chain(user.iter().map(|name| Entry {
            name: name.clone(),
            source: dir(home).display().to_string(),
            theme: load(home, name),
        }))
        .collect()
}

/// Every value the `theme` setting can take, broken files left out.
pub fn names(home: &Path) -> Vec<String> {
    ["auto", "dark", "light"]
        .into_iter()
        .map(String::from)
        .chain(
            list(home)
                .into_iter()
                .filter(|e| e.theme.is_ok())
                .map(|e| e.name),
        )
        .collect()
}

/// Whether the `theme` setting may be `name`.
pub fn check(home: &Path, name: &str) -> Result<()> {
    if name == "auto" || parse_mode(name).is_some() {
        return Ok(());
    }
    load(home, name).map(|_| ())
}

#[derive(Subcommand)]
pub enum ThemeCommand {
    /// List the themes, marking the one in use.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the theme in use.
    Show {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check that a theme file loads.
    Check { path: PathBuf },
    /// Save the theme, as `nyq config set theme NAME` does.
    Set { name: String },
}

/// What `theme` works on a dark and a light background.
fn modes(theme: &Named) -> &'static str {
    match (&theme.dark, &theme.light) {
        (Some(_), Some(_)) => "dark and light",
        (None, Some(_)) => "light",
        _ => "dark",
    }
}

pub fn run(home: &Path, action: Option<ThemeCommand>) -> Result<()> {
    let current = crate::ui::theme::selected(&crate::settings::current().theme);
    match action.unwrap_or(ThemeCommand::List { json: false }) {
        ThemeCommand::List { json } => {
            let entries = list(home);
            let plain = [
                ("auto", "follows the terminal background"),
                ("dark", "nyq's own colors, dark background"),
                ("light", "nyq's own colors, light background"),
            ];
            let mut out = String::new();
            if json {
                let themes: Vec<Value> = plain
                    .iter()
                    .map(|(name, _)| json!({"name": name, "source": "built-in", "ok": true}))
                    .chain(entries.iter().map(|e| {
                        json!({"name": e.name, "source": e.source, "ok": e.theme.is_ok(),
                            "error": e.theme.as_ref().err().map(|e| format!("{e:#}"))})
                    }))
                    .collect();
                out = serde_json::to_string_pretty(&json!({"theme": current, "themes": themes}))?
                    + "\n";
            } else {
                let mut row = |name: &str, detail: String| {
                    let mark = if name == current { "*" } else { " " };
                    out.push_str(&format!("{mark} {name:<16} {detail}\n"));
                };
                for (name, detail) in plain {
                    row(name, detail.into());
                }
                for e in &entries {
                    row(
                        &e.name,
                        match &e.theme {
                            Ok(t) => format!("{}, {}", modes(t), e.source),
                            Err(err) => format!("does not load: {err:#}"),
                        },
                    );
                }
            }
            crate::config_cli::print(&out)
        }
        ThemeCommand::Show { json } => {
            let problem = check(home, &current).err().map(|e| format!("{e:#}"));
            if json {
                println!("{}", json!({"theme": current, "error": problem}));
            } else {
                println!("{current}");
                if let Some(p) = problem {
                    bail!("{p}");
                }
            }
            Ok(())
        }
        ThemeCommand::Check { path } => {
            let theme = read(&path)?;
            let colors = theme.dark.as_ref().or(theme.light.as_ref());
            let missing: Vec<&str> = ROLES
                .iter()
                .zip(colors.into_iter().flatten())
                .filter(|(_, c)| c.is_none())
                .map(|((name, _), _)| *name)
                .collect();
            println!(
                "{}: loads, for a {} background",
                path.display(),
                modes(&theme)
            );
            if !missing.is_empty() {
                println!("nyq's own colors are used for: {}", missing.join(", "));
            }
            Ok(())
        }
        ThemeCommand::Set { name } => crate::config_cli::run(
            home,
            Some(crate::config_cli::ConfigCommand::Set {
                key: "theme".into(),
                value: name,
                workspace: false,
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(home: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir(home)).unwrap();
        std::fs::write(dir(home).join(name), text).unwrap();
    }

    fn role(colors: &Option<Colors>, name: &str) -> Option<Color> {
        colors.unwrap()[ROLES.iter().position(|(n, _)| *n == name).unwrap()]
    }

    #[test]
    fn built_in_themes_have_both_backgrounds() {
        let home = tempfile::tempdir().unwrap();
        for (name, _, _) in BUILTIN {
            let t = load(home.path(), name).unwrap();
            assert!(t.dark.is_some() && t.light.is_some() && t.dark != t.light);
        }
        let t = load(home.path(), "ink-light").unwrap();
        assert!(t.dark.is_none());
        assert_eq!(role(&t.light, "blue"), Some(Color::Rgb(0x34, 0x47, 0x5F)));
        assert!(load(home.path(), "ink-blue").is_err());
        assert_eq!(names(home.path())[..4], ["auto", "dark", "light", "dusk"]);
    }

    #[test]
    fn reads_nyq_and_vs_code_files() {
        let own = parse(r##"{"type": "light", "colors": {"blue": "#12f", "red": 9}}"##).unwrap();
        assert_eq!(role(&own.light, "blue"), Some(Color::Rgb(0x11, 0x22, 0xff)));
        assert_eq!(role(&own.light, "red"), Some(Color::Fixed(9)));
        assert_eq!(role(&own.light, "green"), None);

        let code = parse(
            r##"// a theme
            {"colors": {"editor.foreground": "#ffffff80", /* ansi */ "terminal.ansiBlue": "#0000ff",},
             "tokenColors": [
                {"scope": "keyword.operator", "settings": {"foreground": "#111111"}},
                {"scope": ["storage", "keyword"], "settings": {"foreground": "#222222"}},
                {"scope": "constant.numeric, string // not a comment", "settings": {"foreground": "#333333"}},
             ]}"##,
        )
        .unwrap();
        assert_eq!(role(&code.dark, "bright"), Some(Color::Rgb(255, 255, 255)));
        assert_eq!(role(&code.dark, "blue"), Some(Color::Rgb(0, 0, 255)));
        assert_eq!(role(&code.dark, "magenta"), Some(Color::Rgb(34, 34, 34)));
        assert_eq!(role(&code.dark, "orange"), Some(Color::Rgb(51, 51, 51)));
    }

    #[test]
    fn bad_files_say_why() {
        let err = |text: &str| format!("{:#}", parse(text).unwrap_err());
        assert!(err("{").contains("not valid JSON"));
        assert!(err(r#"{"type": "blue"}"#).contains("type must be"));
        assert!(err(r#"{"colors": {"blue": "azure"}}"#).contains("colors.blue: expected a color"));
        assert!(err("{}").contains("no colors nyq can use"));
    }

    #[test]
    fn files_in_the_themes_folder_are_listed() {
        let home = tempfile::tempdir().unwrap();
        let theme = |mode: &str, blue: &str| {
            format!(r#"{{"type": "{mode}", "colors": {{"blue": "{blue}"}}}}"#)
        };
        write(home.path(), "sea-dark.json", &theme("dark", "#000001"));
        write(home.path(), "sea-light.json", &theme("light", "#000002"));
        write(home.path(), "ink.json", &theme("dark", "#000003"));
        write(home.path(), "broken.json", "{");
        write(home.path(), "notes.txt", "not a theme");
        let all: Vec<(String, bool)> = list(home.path())
            .into_iter()
            .map(|e| (e.name, e.theme.is_ok()))
            .collect();
        let want = [
            ("dusk", true),
            ("harbor", true),
            ("moss", true),
            ("broken", false),
            ("ink", true),
            ("sea", true),
        ];
        assert_eq!(all, want.map(|(n, ok)| (n.to_string(), ok)));
        assert!(!names(home.path()).contains(&"broken".to_string()));
        let sea = load(home.path(), "sea").unwrap();
        assert_eq!(role(&sea.dark, "blue"), Some(Color::Rgb(0, 0, 1)));
        assert_eq!(role(&sea.light, "blue"), Some(Color::Rgb(0, 0, 2)));
        // A user's file wins over the built-in theme of that name.
        assert!(load(home.path(), "ink").unwrap().light.is_none());
    }

    #[test]
    fn names_cannot_leave_the_themes_folder() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("x.json"),
            r##"{"colors": {"red": "#ff0000"}}"##,
        )
        .unwrap();
        for name in ["../x", "/etc/passwd", "", ".x", "a/b", "a\\b"] {
            let e = format!("{:#}", load(home.path(), name).unwrap_err());
            assert!(e.contains("bad theme name"), "{name}: {e}");
        }
        assert!(check(home.path(), "auto").is_ok() && check(home.path(), "nope").is_err());
    }
}
