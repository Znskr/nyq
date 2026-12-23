//! Named themes: the ones nyq ships and the files in `~/.nyq/themes`, plus
//! `nyq theme`. A theme gives the UI's role colors for a dark background, a
//! light one, or both; `ui::theme` puts them on screen.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use nu_ansi_term::Color;
use serde_json::{json, Value};

use crate::settings::schema::closest;
use crate::ui::theme::{parse as parse_mode, Theme, OFF, ROLES};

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

/// The endings of two files that are one theme.
const PAIRS: [(&str, &str); 2] = [("-dark", "-light"), ("_dark", "_light")];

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
    for (dark, light) in PAIRS {
        let (dark, light) = (file(dark), file(light));
        if exists(&dark) && exists(&light) {
            let (d, l) = (read(&dark)?, read(&light)?);
            return Ok(Named {
                dark: d.dark.or(d.light),
                light: l.light.or(l.dark),
            });
        }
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
    read_text(path)
        .and_then(|text| parse(&text))
        .with_context(|| format!("theme file {}", path.display()))
}

fn read_text(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        bail!("not a regular file under 1 MB");
    }
    Ok(std::fs::read_to_string(path)?)
}

fn parse(text: &str) -> Result<Named> {
    let (theme, problems) = examine(text);
    match problems.into_iter().find(|p| p.error) {
        Some(p) => bail!("{}", p.message),
        None => Ok(theme),
    }
}

/// Something wrong in a theme file. An error keeps it from loading.
#[derive(Debug, PartialEq)]
struct Problem {
    error: bool,
    message: String,
}

/// Everything a theme file says, and everything wrong with it.
fn examine(text: &str) -> (Named, Vec<Problem>) {
    let mut problems = Vec::new();
    let mut note = |error, message| problems.push(Problem { error, message });
    let v: Value = match serde_json::from_str(&strip_jsonc(text)) {
        Ok(v) => v,
        Err(e) => {
            note(true, format!("not valid JSON: {e}"));
            return (Named::default(), problems);
        }
    };
    let background = match color(&v["colors"]["editor.background"], None) {
        Some(Color::Rgb(r, g, b)) => Some((r, g, b)),
        _ => None,
    };
    let mode = match v["type"].as_str().or(v["uiTheme"].as_str()) {
        // Files that do not say are for the background they were made on.
        None => background.map_or(Theme::Dark, crate::ui::theme::from_rgb),
        Some("dark" | "hc" | "hcDark" | "vs-dark" | "hc-black") => Theme::Dark,
        Some("light" | "hcLight" | "vs" | "hc-light") => Theme::Light,
        Some(other) => {
            let message = format!("type must be \"dark\" or \"light\", not `{other}`");
            note(true, message);
            Theme::Dark
        }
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
            colors[i] = color(value, background);
            if colors[i].is_none() {
                note(true, format!("{at}: expected a color, got {value}"));
            }
        }
    }
    // VS Code files have hundreds of names nyq does not use. A plain word is
    // more likely a misspelled role.
    for key in v["colors"].as_object().into_iter().flat_map(|c| c.keys()) {
        let plain = key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '_' || c == '-');
        if plain && key != "foreground" && !ROLES.iter().any(|r| r.0 == key) {
            let near = closest(key, ROLES.iter().map(|r| r.0))
                .map(|r| format!(" (did you mean {r}?)"))
                .unwrap_or_default();
            note(false, format!("colors.{key} is not a color nyq uses{near}"));
        }
    }
    if colors.iter().all(Option::is_none) && !problems.iter().any(|p| p.error) {
        problems.push(Problem {
            error: true,
            message: "no colors nyq can use (expected `colors` with names such as `blue` or `terminal.ansiBlue`)".into(),
        });
    }
    let theme = match mode {
        Theme::Dark => Named {
            dark: Some(colors),
            light: None,
        },
        Theme::Light => Named {
            dark: None,
            light: Some(colors),
        },
    };
    (theme, problems)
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

/// `#rgb`, `#rrggbb`, a color index 0-255, or either hex form with alpha,
/// which is mixed with `background` when that is known.
fn color(v: &Value, background: Option<(u8, u8, u8)>) -> Option<Color> {
    let Some(hex) = v.as_str().and_then(|s| s.trim().strip_prefix('#')) else {
        return crate::ui::theme::parse_color(v);
    };
    if !hex.is_ascii() {
        return None;
    }
    let hex: String = match hex.len() {
        3 | 4 => hex.chars().flat_map(|c| [c, c]).collect(),
        _ => hex.to_string(),
    };
    let (rgb, alpha) = match hex.len() {
        8 => (&hex[..6], u16::from_str_radix(&hex[6..], 16).ok()?),
        _ => (hex.as_str(), 255),
    };
    let found = crate::ui::theme::parse_color(&Value::from(format!("#{rgb}")))?;
    let (Color::Rgb(r, g, b), Some(under)) = (found, background) else {
        return Some(found);
    };
    let mix = |over: u8, under: u8| {
        ((u16::from(over) * alpha + u16::from(under) * (255 - alpha)) / 255) as u8
    };
    Some(Color::Rgb(
        mix(r, under.0),
        mix(g, under.1),
        mix(b, under.2),
    ))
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
        PAIRS.iter().find_map(|(dark, light)| {
            let family = stem
                .strip_suffix(dark)
                .or_else(|| stem.strip_suffix(light))?;
            let has = |suffix| stems.contains(&format!("{family}{suffix}"));
            (has(dark) && has(light)).then(|| family.to_string())
        })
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
    ["auto", "dark", "light", OFF]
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
    if name == "auto" || name == OFF || parse_mode(name).is_some() {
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
    /// Print the theme in use, what chose it and the background it is for.
    Show {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check that a theme loads and list everything wrong with it.
    Check {
        /// A theme's name, or a file.
        #[arg(value_name = "NAME|FILE")]
        theme: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Save the theme, as `nyq config set theme NAME` does.
    Set {
        name: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a JSON Schema of theme files, for editors.
    Schema,
}

/// The files of the theme called `name`; none for a built-in one.
fn files(home: &Path, name: &str) -> Vec<PathBuf> {
    let file = |suffix: &str| dir(home).join(format!("{name}{suffix}.json"));
    let found = |suffixes: &[&str]| {
        let paths: Vec<PathBuf> = suffixes.iter().map(|s| file(s)).collect();
        paths.iter().all(|p| p.is_file()).then_some(paths)
    };
    if !valid_name(name) {
        return Vec::new();
    }
    found(&[""])
        .or_else(|| PAIRS.iter().find_map(|(d, l)| found(&[d, l])))
        .unwrap_or_default()
}

/// `nyq theme check`: every problem of a theme's files.
fn check_command(home: &Path, theme: &str, as_json: bool) -> Result<()> {
    let path = Path::new(theme);
    let paths = if theme.contains(std::path::MAIN_SEPARATOR) || path.is_file() {
        vec![path.to_path_buf()]
    } else {
        // An unknown name fails here.
        if files(home, theme).is_empty() {
            check(home, theme)?;
        }
        files(home, theme)
    };
    let mut ok = true;
    let mut reports = Vec::new();
    let mut out = String::new();
    for path in &paths {
        let (found, mut problems) = match read_text(path) {
            Ok(text) => examine(&text),
            Err(e) => {
                let message = format!("{e:#}");
                let error = true;
                (Named::default(), vec![Problem { error, message }])
            }
        };
        problems.sort_by_key(|p| !p.error);
        let loads = !problems.iter().any(|p| p.error);
        ok &= loads;
        let colors = found.dark.as_ref().or(found.light.as_ref());
        let missing: Vec<&str> = ROLES
            .iter()
            .zip(colors.into_iter().flatten())
            .filter(|(_, c)| loads && c.is_none())
            .map(|((name, _), _)| *name)
            .collect();
        if as_json {
            let problems: Vec<Value> = problems
                .iter()
                .map(|p| {
                    let severity = if p.error { "error" } else { "warning" };
                    json!({"severity": severity, "message": p.message})
                })
                .collect();
            reports.push(json!({"path": path, "ok": loads, "problems": problems,
                "background": loads.then(|| modes(&found)), "missing": missing}));
            continue;
        }
        out.push_str(&if loads {
            let background = modes(&found);
            format!("{}: loads, for a {background} background\n", path.display())
        } else {
            format!("{}: does not load\n", path.display())
        });
        for p in &problems {
            let severity = if p.error { "error" } else { "warning" };
            out.push_str(&format!("  {severity}: {}\n", p.message));
        }
        if !missing.is_empty() {
            let missing = missing.join(", ");
            out.push_str(&format!("nyq's own colors are used for: {missing}\n"));
        }
    }
    if as_json {
        println!("{:#}", json!({"theme": theme, "ok": ok, "files": reports}));
        if !ok {
            // The JSON already says what is wrong.
            std::process::exit(1);
        }
        return Ok(());
    }
    if paths.is_empty() {
        out = format!("{theme}: built-in\n");
    }
    crate::config_cli::print(&crate::textsafe::escape_controls(&out))?;
    anyhow::ensure!(ok, "the theme does not load");
    Ok(())
}

/// What chose the theme, its files, and the background its colors are for.
fn describe(home: &Path, current: &str) -> Value {
    use crate::ui::theme;
    let setting = &crate::settings::current().theme;
    let from_env = std::env::var("NYQ_THEME").is_ok_and(|v| v.trim() == current)
        && check(home, current).is_ok();
    let origin = if from_env {
        "env:NYQ_THEME".to_string()
    } else {
        let all = crate::settings::dump_config();
        all["settings"]["theme"]["source"]
            .as_str()
            .unwrap_or("default")
            .to_string()
    };
    theme::init(setting, false);
    let only = match load(home, current) {
        Ok(t) => t.dark.is_none() || t.light.is_none(),
        Err(_) => parse_mode(current).is_some(),
    };
    let known = if only {
        "the theme"
    } else if std::env::var_os("COLORFGBG").is_some() {
        "COLORFGBG"
    } else {
        "assumed; the interactive UI asks the terminal"
    };
    json!({"theme": current, "origin": origin, "files": files(home, current),
        "background": if theme::light_on() { "light" } else { "dark" }, "background_from": known,
        "error": check(home, current).err().map(|e| format!("{e:#}"))})
}

/// A JSON Schema of the theme files nyq defines (VS Code's have more).
fn schema() -> Value {
    let color = json!({"anyOf": [
        {"type": "string", "pattern": "^#([0-9a-fA-F]{3,4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$"},
        {"type": "integer", "minimum": 0, "maximum": 255}
    ]});
    let colors: serde_json::Map<String, Value> = ROLES
        .iter()
        .map(|(name, _)| (name.to_string(), color.clone()))
        .collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "nyq theme",
        "type": "object",
        "required": ["colors"],
        "properties": {
            "$schema": {"type": "string"},
            "name": {"type": "string"},
            "type": {"enum": ["dark", "light"], "description": "the background the colors are for"},
            "colors": {"type": "object", "properties": colors},
        },
    })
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
                (OFF, "the terminal's own colors"),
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
            let shown = describe(home, &current);
            if json {
                println!("{shown}");
                return Ok(());
            }
            println!("{current}");
            if let Some(p) = shown["error"].as_str() {
                bail!("{p}");
            }
            let text = |key: &str| shown[key].as_str().unwrap_or_default().to_string();
            println!("  set by: {}", text("origin"));
            for file in files(home, &current) {
                println!("  file: {}", file.display());
            }
            println!(
                "  background: {} ({})",
                text("background"),
                text("background_from")
            );
            Ok(())
        }
        ThemeCommand::Check { theme, json } => check_command(home, &theme, json),
        ThemeCommand::Set { name, json } if json => {
            check(home, &name)?;
            let change = (vec!["theme".to_string()], Some(Value::from(name.as_str())));
            crate::settings::file::write_changes(home, &[change])?;
            let path = crate::settings::file::user_path(home);
            println!("{}", json!({"theme": name, "saved_in": path}));
            Ok(())
        }
        ThemeCommand::Set { name, .. } => crate::config_cli::run(
            home,
            Some(crate::config_cli::ConfigCommand::Set {
                key: "theme".into(),
                value: name,
                workspace: false,
            }),
        ),
        ThemeCommand::Schema => crate::config_cli::print(&format!("{:#}\n", schema())),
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
        assert_eq!(
            names(home.path())[..5],
            ["auto", "dark", "light", "off", "dusk"]
        );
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
    fn every_problem_is_listed_and_words_get_a_suggestion() {
        let (_, found) = examine(
            r##"{"type": "blue", "colors": {"red": "azure", "blu": "#123456", "tab.border": "#fff"}}"##,
        );
        let text: Vec<_> = found
            .iter()
            .map(|p| (p.error, p.message.as_str()))
            .collect();
        assert_eq!(text.len(), 3, "{text:?}");
        assert!(text[0].0 && text[0].1.starts_with("type must be"));
        assert!(text[1].0 && text[1].1.starts_with("colors.red"));
        assert_eq!(
            text[2],
            (
                false,
                "colors.blu is not a color nyq uses (did you mean blue?)"
            )
        );
    }

    #[test]
    fn the_editor_background_sets_the_mode_and_takes_alpha() {
        let t =
            parse(r##"{"colors": {"editor.background": "#ffffff", "foreground": "#00000080"}}"##)
                .unwrap();
        assert!(t.dark.is_none());
        assert_eq!(role(&t.light, "mid"), Some(Color::Rgb(127, 127, 127)));
    }

    #[test]
    fn schema_covers_every_role() {
        let colors = &schema()["properties"]["colors"]["properties"];
        assert_eq!(colors.as_object().unwrap().len(), ROLES.len());
    }

    #[test]
    fn files_in_the_themes_folder_are_listed() {
        let home = tempfile::tempdir().unwrap();
        let theme = |mode: &str, blue: &str| {
            format!(r#"{{"type": "{mode}", "colors": {{"blue": "{blue}"}}}}"#)
        };
        write(home.path(), "sea-dark.json", &theme("dark", "#000001"));
        write(home.path(), "sea-light.json", &theme("light", "#000002"));
        write(home.path(), "tide_dark.json", &theme("dark", "#000004"));
        write(home.path(), "tide_light.json", &theme("light", "#000005"));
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
            ("tide", true),
        ];
        assert_eq!(all, want.map(|(n, ok)| (n.to_string(), ok)));
        assert!(!names(home.path()).contains(&"broken".to_string()));
        let sea = load(home.path(), "sea").unwrap();
        assert_eq!(role(&sea.dark, "blue"), Some(Color::Rgb(0, 0, 1)));
        assert_eq!(role(&sea.light, "blue"), Some(Color::Rgb(0, 0, 2)));
        assert!(load(home.path(), "tide").unwrap().light.is_some());
        assert_eq!(files(home.path(), "tide").len(), 2);
        assert!(files(home.path(), "moss").is_empty());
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
