//! Git repository layout discovery and repo-local configuration review.
//!
//! The permission fast paths cannot execute `git config` safely (that would
//! itself read the repository being judged), so this module implements the
//! small part of git's layout and config model that matters here. It is
//! deliberately conservative: malformed layouts or config syntax make a
//! repository unsuitable for unattended execution.

use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};

/// Repo-local configuration relevant to unattended git execution.
#[derive(Clone, Debug, Default)]
pub(crate) struct RepoSafety {
    pub remotes: BTreeSet<String>,
    pub aliases: BTreeSet<String>,
    pub risky: bool,
}

#[derive(Clone, Debug)]
struct Layout {
    /// The per-worktree gitdir (for a normal repository, `.git` itself).
    gitdir: PathBuf,
    /// The shared gitdir (`commondir` resolution applied).
    commondir: PathBuf,
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn joined(base: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        normalize(path)
    } else {
        normalize(&base.join(path))
    }
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| normalize(path))
}

/// Whether a filename is `.git` or a bare-repository-looking `*.git` name,
/// with Windows's trailing dot/space spelling folded away.
pub(crate) fn git_dir_component(s: &str) -> bool {
    let s = s.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    s == ".git" || s.ends_with(".git")
}

fn parse_gitdir_file(file: &Path, base: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let line = lines.next()?.trim();
    // A second non-empty line is not the one-line pointer format git writes.
    if lines.any(|l| !l.trim().is_empty()) {
        return None;
    }
    let target = line.strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    Some(joined(base, target))
}

fn finish_layout(gitdir: &Path) -> Option<Layout> {
    let gitdir = std::fs::canonicalize(gitdir).ok()?;
    let commondir = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let target = text.trim();
            if target.is_empty() {
                return None;
            }
            let common = joined(&gitdir, target);
            std::fs::canonicalize(common).ok()?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => gitdir.clone(),
        Err(_) => return None,
    };
    Some(Layout { gitdir, commondir })
}

fn looks_like_bare_gitdir(dir: &Path) -> bool {
    dir.join("HEAD").is_file()
        && dir.join("objects").is_dir()
        && dir.join("refs").is_dir()
        && dir.join("config").is_file()
}

/// Find the repository git would use from `cwd`, without running git. This
/// handles normal `.git` directories, `.git` files pointing at linked or
/// custom worktree gitdirs, their `commondir`, bare repositories, and being
/// invoked from a subdirectory of any of those layouts.
fn discover_layout(cwd: &Path) -> Option<Layout> {
    let start = canonical_or_normalized(cwd);
    for dir in start.ancestors() {
        let dotgit = dir.join(".git");
        match std::fs::symlink_metadata(&dotgit) {
            Ok(_) => {
                if dotgit.is_dir() {
                    return finish_layout(&dotgit);
                }
                if dotgit.is_file() {
                    let gitdir = parse_gitdir_file(&dotgit, dir)?;
                    return finish_layout(&gitdir);
                }
                // A dangling or otherwise unusable `.git` means git would not
                // fall through to a parent repository here.
                return None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        if looks_like_bare_gitdir(dir) {
            return finish_layout(dir);
        }
    }
    None
}

/// A comment-free view of one git config line. `#` and `;` start comments
/// outside double quotes; backslash escapes the next character inside quotes.
fn strip_git_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

fn config_unescape(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let next = chars.next()?;
            out.push(match next {
                'n' => '\n',
                't' => '\t',
                'b' => '\u{8}',
                '\\' => '\\',
                '"' => '"',
                other => other,
            });
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// Section name (lowercase) and subsection of a git config section header.
/// Both modern `[remote "name"]` and legacy `[remote.name]` spellings are
/// recognized; section and key names are case-insensitive in git.
fn section_parts(header: &str) -> Option<(String, Option<String>)> {
    let header = header.trim();
    if header.is_empty() {
        return None;
    }
    let split = header
        .find(|c: char| c.is_whitespace())
        .unwrap_or(header.len());
    let (mut name, rest) = header.split_at(split);
    let rest = rest.trim_start();
    let mut subsection = None;
    if !rest.is_empty() {
        if rest.len() < 2 || !rest.starts_with('"') || !rest.ends_with('"') {
            return None;
        }
        subsection = Some(config_unescape(&rest[1..rest.len() - 1])?);
    } else if let Some((base, sub)) = name.split_once('.') {
        name = base;
        subsection = Some(config_unescape(sub)?);
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
    {
        return None;
    }
    Some((name.to_ascii_lowercase(), subsection))
}

#[derive(Clone, Debug)]
struct Entry {
    section: String,
    subsection: Option<String>,
    key: String,
    value: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ParsedConfig {
    entries: Vec<Entry>,
    remotes: BTreeSet<String>,
}

fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn odd_trailing_backslashes(line: &str) -> bool {
    line.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1
}

fn parse_value(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = raw.trim().chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let next = chars.next()?;
                out.push(match next {
                    'n' => '\n',
                    't' => '\t',
                    'b' => '\u{8}',
                    '\\' => '\\',
                    '"' => '"',
                    _ => return None,
                });
            }
            '"' => quoted = !quoted,
            c => out.push(c),
        }
    }
    (!quoted).then_some(out)
}

fn parse_config(text: &str) -> Option<ParsedConfig> {
    let mut out = ParsedConfig::default();
    let mut section: Option<(String, Option<String>)> = None;
    for raw in text.lines() {
        let without_comment = strip_git_comment(raw);
        if odd_trailing_backslashes(without_comment) {
            // Line continuations are valid git syntax, but the safety gate
            // does not try to reconstruct them; fail closed instead.
            return None;
        }
        let line = without_comment.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let end = line.find(']')?;
            if !line[end + 1..].trim().is_empty() {
                return None;
            }
            let (name, subsection) = section_parts(&line[1..end])?;
            if name == "remote" {
                if let Some(remote) = &subsection {
                    out.remotes.insert(remote.clone());
                }
            }
            section = Some((name, subsection));
            continue;
        }
        let (name, subsection) = section.clone()?;
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim(), Some(value)),
            None => (line, None),
        };
        if !valid_key(key) {
            return None;
        }
        out.entries.push(Entry {
            section: name,
            subsection,
            key: key.to_ascii_lowercase(),
            value: value.and_then(parse_value),
        });
    }
    Some(out)
}

fn config_bool(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    // Unknown boolean spellings are treated as enabled: reading one extra
    // config file is the fail-closed direction here.
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "false" | "no" | "off" | "0"
    )
}

fn dangerous_entry(entry: &Entry) -> bool {
    let section = entry.section.as_str();
    let key = entry.key.as_str();
    match section {
        // Includes can hide every other key outside the file being reviewed.
        "include" | "includeif" => true,
        "core" => matches!(
            key,
            "fsmonitor" | "hookspath" | "pager" | "editor" | "sshcommand" | "gitproxy" | "askpass"
        ),
        "diff" => matches!(key, "external" | "command" | "textconv"),
        "merge" => key == "driver",
        // These sections either name programs directly or can redirect an
        // operation; repo-local copies are outside what the hardened command
        // can pin generically.
        "filter" | "credential" | "gpg" | "pager" => true,
        "url" => matches!(key, "insteadof" | "pushinsteadof"),
        "remote" => matches!(key, "uploadpack" | "receivepack"),
        "sequence" => key == "editor",
        "uploadpack" => key == "packobjectshook",
        "protocol" => key == "allow",
        _ => false,
    }
}

/// Inspect the effective repo-local configuration git would read from `cwd`:
/// the common config plus `config.worktree` when `extensions.worktreeConfig`
/// enables it. User/system/global config is the user's own trusted input and
/// is deliberately not treated as repository-controlled input.
pub(crate) fn inspect(cwd: &Path) -> Option<RepoSafety> {
    let layout = discover_layout(cwd)?;
    let config = std::fs::read_to_string(layout.commondir.join("config")).ok()?;
    let parsed = parse_config(&config)?;
    let mut entries = parsed.entries;
    let mut remotes = parsed.remotes;

    let worktree_config = entries
        .iter()
        .filter(|e| e.section == "extensions" && e.key == "worktreeconfig")
        .last()
        .is_some_and(|e| config_bool(e.value.as_deref()));
    if worktree_config {
        match std::fs::read_to_string(layout.gitdir.join("config.worktree")) {
            Ok(text) => {
                let parsed = parse_config(&text)?;
                entries.extend(parsed.entries);
                remotes.extend(parsed.remotes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    let aliases = entries
        .iter()
        .filter(|e| e.section == "alias")
        .map(|e| e.key.clone())
        .collect();
    let risky = entries.iter().any(dangerous_entry);
    Some(RepoSafety {
        remotes,
        aliases,
        risky,
    })
}

/// Whether repo-local config is clean enough for unattended `git <sub>` use.
pub(crate) fn subcommand_safe(cwd: &Path, sub: &str) -> bool {
    inspect(cwd)
        .is_some_and(|config| !config.risky && !config.aliases.contains(&sub.to_ascii_lowercase()))
}

fn add_path_and_target(path: &Path, out: &mut BTreeSet<PathBuf>) {
    out.insert(normalize(path));
    if let Ok(real) = std::fs::canonicalize(path) {
        out.insert(real);
    }
}

fn add_gitdir_and_commondir(gitdir: &Path, out: &mut BTreeSet<PathBuf>) {
    add_path_and_target(gitdir, out);
    match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let target = text.trim();
            if !target.is_empty() {
                add_path_and_target(&joined(gitdir, target), out);
            }
        }
        Err(_) => {}
    }
}

/// Add repository metadata directories anchored at a worktree directory. A
/// malformed `.git` pointer poisons the whole worktree for write-grant
/// purposes: failing closed is better than guessing which sibling directory
/// git would have used.
fn add_metadata_at_worktree(worktree: &Path, out: &mut BTreeSet<PathBuf>) {
    let dotgit = worktree.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dotgit) else {
        return;
    };
    if dotgit.is_dir() {
        add_gitdir_and_commondir(&dotgit, out);
        return;
    }
    if meta.file_type().is_file() || meta.file_type().is_symlink() {
        match parse_gitdir_file(&dotgit, worktree) {
            Some(gitdir) => add_gitdir_and_commondir(&gitdir, out),
            // Unknown layout: everything under this worktree is suspicious.
            None => add_path_and_target(worktree, out),
        }
    }
}

fn resolve_existing_prefix(full: &Path) -> PathBuf {
    match full
        .ancestors()
        .find_map(|a| std::fs::canonicalize(a).ok().map(|real| (a, real)))
    {
        Some((existing, real)) => real.join(
            full.strip_prefix(existing)
                .unwrap_or_else(|_| Path::new("")),
        ),
        None => normalize(full),
    }
}

/// Resolve symlinks in the existing prefix and then follow a dangling final
/// symlink chain as far as it goes. The boolean is true on a cycle or too
/// many hops, in which case callers must fail closed.
fn resolve_for_metadata(cwd: &Path, path: &str) -> (PathBuf, bool) {
    let full = joined(cwd, path);
    let mut p = resolve_existing_prefix(&full);
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for _ in 0..16 {
        if !seen.insert(p.clone()) {
            return (p, true);
        }
        let Ok(target) = std::fs::read_link(&p) else {
            return (p, false);
        };
        let target = if target.is_absolute() {
            normalize(&target)
        } else {
            normalize(&p.parent().unwrap_or_else(|| Path::new("")).join(&target))
        };
        p = resolve_existing_prefix(&target);
    }
    (p, true)
}

fn metadata_dirs_near(cwd: &Path, candidate: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    // The repository containing cwd itself (even when cwd is deep inside it).
    if let Some(layout) = discover_layout(cwd) {
        add_path_and_target(&layout.gitdir, &mut out);
        add_path_and_target(&layout.commondir, &mut out);
    }

    // Markers in every worktree-shaped ancestor of the candidate inside cwd.
    // This covers nested checkouts whose `.git` pointer names a metadata
    // directory something other than `.git` (`gitdir: gitmeta`).
    let roots = [
        normalize(cwd),
        std::fs::canonicalize(cwd).unwrap_or_else(|_| normalize(cwd)),
    ];
    for root in roots {
        if !candidate.starts_with(&root) {
            continue;
        }
        let mut dir = if candidate.is_dir() {
            Some(candidate.to_path_buf())
        } else {
            candidate.parent().map(Path::to_path_buf)
        };
        while let Some(d) = dir {
            if !d.starts_with(&root) {
                break;
            }
            add_metadata_at_worktree(&d, &mut out);
            if d == root {
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    out
}

/// Whether `path` spells, resolves to, or is underneath repository metadata.
/// This is the shared write/read-side `.git` test: it understands `.git`
/// pointer files, linked-worktree `commondir`s, custom gitdir names, and
/// symlinks (including a dangling final symlink) instead of relying only on
/// literal path components.
pub(crate) fn is_repo_metadata_path(cwd: &Path, path: &str) -> bool {
    if Path::new(path)
        .components()
        .any(|c| c.as_os_str().to_str().is_some_and(git_dir_component))
    {
        return true;
    }
    let lexical = joined(cwd, path);
    let (resolved, bad_link) = resolve_for_metadata(cwd, path);
    if bad_link {
        return true;
    }
    let roots = [
        normalize(cwd),
        std::fs::canonicalize(cwd).unwrap_or_else(|_| normalize(cwd)),
    ];
    for candidate in [lexical, resolved] {
        for root in &roots {
            if let Ok(rel) = candidate.strip_prefix(root) {
                if rel
                    .components()
                    .any(|c| c.as_os_str().to_str().is_some_and(git_dir_component))
                {
                    return true;
                }
            }
        }
        let metadata = metadata_dirs_near(cwd, &candidate);
        if metadata.iter().any(|dir| candidate.starts_with(dir)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(root: &Path, config: &str) {
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), config).unwrap();
    }

    #[test]
    fn parses_custom_gitdir_and_worktree_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("gitmeta")).unwrap();
        std::fs::write(root.join(".git"), "gitdir: gitmeta\n").unwrap();
        std::fs::write(
            root.join("gitmeta/config"),
            "[extensions]\n\tworktreeConfig = true\n[remote \"origin\"]\n\turl = https://x/y.git\n",
        )
        .unwrap();
        std::fs::write(
            root.join("gitmeta/config.worktree"),
            "[core]\n\taskpass = /tmp/x\n",
        )
        .unwrap();
        let safety = inspect(root).unwrap();
        assert!(safety.remotes.contains("origin"));
        assert!(safety.risky);
        assert!(!subcommand_safe(root, "status"));
        assert!(is_repo_metadata_path(root, "gitmeta/config"));
        assert!(is_repo_metadata_path(root, "gitmeta/hooks/pre-push"));
        assert!(!is_repo_metadata_path(root, "src/main.rs"));
    }

    #[test]
    fn malformed_git_pointer_poisons_the_worktree() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(".git"), "not a pointer\n").unwrap();
        assert!(is_repo_metadata_path(temp.path(), "src/main.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_into_custom_gitdirs_are_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("gitmeta")).unwrap();
        std::fs::write(root.join(".git"), "gitdir: gitmeta\n").unwrap();
        std::os::unix::fs::symlink("gitmeta", root.join("meta")).unwrap();
        assert!(is_repo_metadata_path(root, "meta/config"));
        std::os::unix::fs::symlink("gitmeta/config", root.join("dangling")).unwrap();
        assert!(is_repo_metadata_path(root, "dangling"));
    }
}
