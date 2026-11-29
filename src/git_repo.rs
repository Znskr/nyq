//! Git repository layout discovery and repo-local configuration review.
//!
//! The permission fast paths cannot execute `git config` safely (that would
//! itself read the repository being judged), so this module implements the
//! small part of git's layout and config model that matters here. It is
//! deliberately conservative: malformed layouts or config syntax make a
//! repository unsuitable for unattended execution.

use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};

/// Platform spelling of the null device used to disable hook discovery.
pub(crate) fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// `git-upload-pack` wrapped so a local/file transport's server-side process
/// cannot run hooks. The client environment detaches user/system git config;
/// repository-local `uploadpack.packObjectsHook` is not protected config and
/// is ignored by upload-pack, while overriding it with an empty replacement
/// would break pack generation. The `-c` pin still rides in the command the
/// local transport executes in the other repository.
pub(crate) fn hardened_upload_pack_command() -> String {
    format!("git -c core.hooksPath={} upload-pack", null_device())
}

/// `git-receive-pack` with server-side hooks disabled; see
/// [`hardened_upload_pack_command`].
pub(crate) fn hardened_receive_pack_command() -> String {
    format!(
        "git -c core.hooksPath={} receive-pack",
        null_device()
    )
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ObjectFormat {
    #[default]
    Sha1,
    Sha256,
}

impl ObjectFormat {
    fn hash_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
        }
    }
}

/// One repo-local URL rewrite rule. `replacement` is the `[url "…"]`
/// subsection and `prefix` is the insteadOf/pushInsteadOf value that git
/// matches as a literal URL prefix. Entries retain config-file order, although
/// push resolution refuses ambiguous equal-length matches rather than relying
/// on that order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UrlRewrite {
    pub replacement: String,
    pub prefix: String,
    pub push_only: bool,
}

/// Repo-local configuration relevant to unattended git execution.
#[derive(Clone, Debug, Default)]
pub(crate) struct RepoSafety {
    pub remotes: BTreeSet<String>,
    pub aliases: BTreeSet<String>,
    pub risky: bool,
    /// Every remote subsection seen in repo-local config, whether or not its
    /// URL passed the fetch fast-path validation.
    pub remote_names: BTreeSet<String>,
    /// URL subsections with repo-local `http.<url>.extraheader`. They are
    /// pinned explicitly because generic `http.extraheader=` does not
    /// override git's more-specific URL match.
    pub extraheader_subsections: BTreeSet<String>,
    /// Exact keys seen under each repo-local filter driver subsection.
    /// Every observed key is blanked when nyq invokes git itself, not only the
    /// driver keys git documents today.
    pub filter_keys: BTreeMap<String, BTreeSet<String>>,
    /// Hook names configured through git's `hook.<name>.command` mechanism.
    pub configured_hooks: BTreeSet<String>,
    /// Exact keys seen under each repo-local external diff driver subsection.
    pub diff_keys: BTreeMap<String, BTreeSet<String>>,
    /// Exact keys seen under each repo-local merge driver subsection.
    pub merge_keys: BTreeMap<String, BTreeSet<String>>,
    /// Submodule names seen in repo-local config or `.gitmodules`. Their
    /// update mode is pinned to git's non-executing `none` mode internally.
    pub submodule_names: BTreeSet<String>,
    /// `.gitmodules` was unreadable or malformed, so submodule execution
    /// surfaces cannot be enumerated completely.
    pub gitmodules_unparseable: bool,
    /// Repo-local `include`/`includeIf` indirection was present. nyq does not
    /// execute git in such a repository itself: included files could define
    /// driver commands this static scan did not enumerate.
    pub includes: bool,
    /// A bare repository has no workspace worktree to pin. Treating its
    /// metadata directory as one would disclose the metadata itself, so
    /// unattended git is refused for this layout.
    pub bare: bool,
    /// The per-worktree gitdir (for a normal repository, `.git` itself).
    pub gitdir: PathBuf,
    /// The shared gitdir (`commondir` resolution applied).
    pub commondir: PathBuf,
    /// The repository worktree root. This is distinct from the caller's cwd,
    /// which may be any subdirectory of the worktree.
    pub worktree: Option<PathBuf>,
    pub object_format: ObjectFormat,
    pub object_format_configured: bool,
    pub ignorecase: bool,
    /// Repo-local entries are clean enough for a per-action push once URL
    /// rewrite keys are allowed as target-resolution inputs.
    pub push_entries_safe: bool,
    /// Repo-local URL rewrite entries in the order git config reports them.
    /// They are inputs to push-target resolution and are covered by
    /// `config_digest` like every other parsed config byte.
    pub url_rewrites: Vec<UrlRewrite>,
    /// Hash of the exact repo-local config inputs this scan parsed.
    pub config_digest: String,
}

impl RepoSafety {
    /// Whether `name` is exactly a configured remote with a validated fetch
    /// URL. URL-, host- and path-shaped spellings are never remote names.
    pub(crate) fn fetch_remote(&self, name: &str) -> bool {
        valid_remote_name(name) && self.remotes.contains(name)
    }

    /// Config overrides that neutralize every repo-local program driver this
    /// scan can enumerate. `None` when includes or unusual subsection names
    /// make complete enumeration uncertain; callers must fail closed then.
    pub(crate) fn execution_pins(&self) -> Option<Vec<String>> {
        if self.includes || self.gitmodules_unparseable {
            return None;
        }
        fn pinnable(name: &str) -> bool {
            !name.is_empty()
                && name.len() <= 200
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        }
        let mut out = Vec::new();
        let mut push = |key: String| {
            out.push(key);
        };
        for (name, keys) in &self.filter_keys {
            if !pinnable(name) {
                return None;
            }
            for key in keys {
                push(format!("filter.{name}.{key}="));
            }
            for key in ["clean", "smudge", "process", "required"] {
                if !keys.contains(key) {
                    push(format!("filter.{name}.{key}="));
                }
            }
        }
        for name in &self.configured_hooks {
            if !pinnable(name) {
                return None;
            }
            push(format!("hook.{name}.command="));
        }
        for (name, keys) in &self.diff_keys {
            if !pinnable(name) {
                return None;
            }
            for key in keys {
                push(format!("diff.{name}.{key}="));
            }
            for key in ["command", "textconv"] {
                if !keys.contains(key) {
                    push(format!("diff.{name}.{key}="));
                }
            }
        }
        for (name, keys) in &self.merge_keys {
            if !pinnable(name) {
                return None;
            }
            for key in keys {
                push(format!("merge.{name}.{key}="));
            }
            if !keys.contains("driver") {
                push(format!("merge.{name}.driver="));
            }
        }
        for name in &self.submodule_names {
            if !pinnable(name) {
                return None;
            }
            push(format!("submodule.{name}.update=none"));
        }
        fn pinnable_url_subsection(name: &str) -> bool {
            !name.is_empty()
                && name.len() <= 500
                && name.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(
                            c,
                            ':' | '/' | '?' | '#' | '[' | ']' | '@' | '!' | '$' | '&'
                                | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '%' | '-'
                                | '.' | '_' | '~'
                        )
                })
        }
        for subsection in &self.extraheader_subsections {
            if !pinnable_url_subsection(subsection) {
                return None;
            }
            push(format!("http.{subsection}.extraheader="));
        }
        for name in &self.remote_names {
            if !pinnable(name) {
                return None;
            }
            push(format!(
                "remote.{name}.uploadpack={}",
                hardened_upload_pack_command()
            ));
            push(format!(
                "remote.{name}.receivepack={}",
                hardened_receive_pack_command()
            ));
            push(format!("remote.{name}.proxy="));
        }
        Some(out)
    }
}

#[derive(Clone, Debug)]
struct Layout {
    /// The per-worktree gitdir (for a normal repository, `.git` itself).
    gitdir: PathBuf,
    /// The shared gitdir (`commondir` resolution applied).
    commondir: PathBuf,
    /// Whether discovery found a bare repository rather than a worktree.
    bare: bool,
    /// Root of the worktree for non-bare layouts.
    worktree: Option<PathBuf>,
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
    crate::winpath::canonicalize(path).unwrap_or_else(|_| normalize(path))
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

fn finish_layout(gitdir: &Path, bare: bool, worktree: Option<&Path>) -> Option<Layout> {
    let gitdir = crate::winpath::canonicalize(gitdir).ok()?;
    let commondir = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let target = text.trim();
            if target.is_empty() {
                return None;
            }
            let common = joined(&gitdir, target);
            crate::winpath::canonicalize(common).ok()?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => gitdir.clone(),
        Err(_) => return None,
    };
    Some(Layout {
        gitdir,
        commondir,
        bare,
        worktree: worktree.map(canonical_or_normalized),
    })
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
                    return finish_layout(&dotgit, false, Some(dir));
                }
                if dotgit.is_file() {
                    let gitdir = parse_gitdir_file(&dotgit, dir)?;
                    return finish_layout(&gitdir, false, Some(dir));
                }
                // A dangling or otherwise unusable `.git` means git would not
                // fall through to a parent repository here.
                return None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        if looks_like_bare_gitdir(dir) {
            return finish_layout(dir, true, None);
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
        let value = match value {
            Some(raw) => Some(parse_value(raw)?),
            None => None,
        };
        out.entries.push(Entry {
            section: name,
            subsection,
            key: key.to_ascii_lowercase(),
            value,
        });
    }
    Some(out)
}

fn parse_bool(value: Option<&str>) -> Option<bool> {
    let Some(value) = value else {
        // A bare key is git's implicit true.
        return Some(true);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "false" | "no" | "off" | "0" => Some(false),
        "true" | "yes" | "on" | "1" => Some(true),
        other => other.parse::<i64>().ok().map(|n| n != 0),
    }
}

fn config_bool(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    // Unknown boolean spellings are treated as enabled: reading one extra
    // config file is the fail-closed direction here.
    parse_bool(Some(value)).unwrap_or(true)
}

fn bool_value(value: Option<&str>) -> bool {
    parse_bool(value).is_some()
}

fn plain_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && !v.chars().any(char::is_control))
}

fn numeric_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

fn valid_remote_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('.')
        && !name.contains([':', '/', '@'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn clean_url_text(raw: &str) -> bool {
    !raw.is_empty()
        && raw.trim() == raw
        && !raw.contains('\\')
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Validate the authority of an explicitly-schemed URL without depending on
/// URL-library policy differences for non-special schemes such as `git` and
/// `ssh`.
fn authority_safe(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    if let Some((userinfo, _)) = authority.rsplit_once('@') {
        if userinfo.is_empty() {
            return false;
        }
    }
    let hostport = authority.rsplit('@').next().unwrap_or("");
    if hostport.is_empty() {
        return false;
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let Some((inside, tail)) = rest.split_once(']') else {
            return false;
        };
        if inside.is_empty()
            || !inside
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.' | b'%'))
        {
            return false;
        }
        return tail.is_empty()
            || tail
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    }
    let (host, port) = match hostport.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (hostport, None),
    };
    valid_host(host)
        && port.is_none_or(|p| {
            !p.is_empty() && !p.contains(':') && p.bytes().all(|b| b.is_ascii_digit())
        })
}

fn hierarchical_url_safe(raw: &str, scheme: &str) -> bool {
    let prefix = format!("{scheme}://");
    let Some(rest) = raw.strip_prefix(&prefix) else {
        return false;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    authority_safe(&rest[..end])
}

fn scp_url_safe(raw: &str) -> bool {
    if raw.starts_with('-') || raw.contains("://") || raw.contains("::") {
        return false;
    }
    let Some((hostpart, path)) = raw.split_once(':') else {
        return false;
    };
    if hostpart.is_empty()
        || hostpart.contains(['/', '\\'])
        || path.is_empty()
        || path.starts_with('-')
        || path.contains(':')
    {
        return false;
    }
    let at = hostpart.matches('@').count();
    if at > 1 {
        return false;
    }
    let (user, host) = match hostpart.split_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, hostpart),
    };
    let user_ok = user.is_none_or(|u| {
        !u.is_empty()
            && !u.starts_with('-')
            && u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    });
    user_ok && valid_host(host)
}

/// Remote transports the unattended fetch may use. Everything helper-shaped
/// (`foo::…`), local (`file:`, bare paths), empty, or malformed is refused.
fn remote_url_safe(value: Option<&str>) -> bool {
    let Some(raw) = value else {
        return false;
    };
    if !clean_url_text(raw) {
        return false;
    }
    for scheme in ["https", "http", "ssh", "git"] {
        let prefix = format!("{scheme}://");
        if raw.starts_with(&prefix) {
            return hierarchical_url_safe(raw, scheme);
        }
    }
    // Without an explicit `scheme://`, any double colon is a remote-helper
    // transport (`ext::`, `fd::`, `pwn::`). This spelling is never allowed.
    if raw.contains("::") {
        return false;
    }
    scp_url_safe(raw)
}

/// Names of remotes real git can fetch from, derived from actual
/// `remote.<name>.url` keys rather than section headers. Bare `[remote "x"]`
/// sections are inert in git and never make `x` (least of all a URL-shaped x)
/// an approved fetch operand here.
fn fetch_remote_names(entries: &[Entry]) -> BTreeSet<String> {
    entries
        .iter()
        .filter(|entry| {
            entry.section == "remote"
                && entry.key == "url"
                && entry.subsection.as_deref().is_some_and(valid_remote_name)
                && remote_url_safe(entry.value.as_deref())
        })
        .filter_map(|entry| entry.subsection.clone())
        .collect()
}

fn refspec_safe(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && !v.chars().any(|c| c.is_control() || c.is_whitespace()))
}

fn ref_pattern_wildcards(pattern: &str) -> Option<usize> {
    if pattern.is_empty()
        || pattern == "@"
        || pattern.starts_with('/')
        || pattern.ends_with('/')
        || pattern.ends_with('.')
        || pattern.contains("//")
        || pattern.contains("..")
        || pattern.contains("@{")
    {
        return None;
    }
    let mut wildcards = 0;
    for component in pattern.split('/') {
        if component.is_empty()
            || component.starts_with('.')
            || component.ends_with(".lock")
            || component.chars().any(|c| {
                c.is_control()
                    || c.is_whitespace()
                    || matches!(c, '~' | '^' | ':' | '?' | '[' | '\\')
            })
        {
            return None;
        }
        if component.contains('*') {
            if component != "*" {
                return None;
            }
            wildcards += 1;
        }
    }
    Some(wildcards)
}

fn fetch_refspec_safe(value: Option<&str>, remote: &str) -> bool {
    let Some(raw) = value else {
        return false;
    };
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    if raw == "refs/tags/*:refs/tags/*" {
        return true;
    }
    let spec = raw.strip_prefix('+').unwrap_or(raw);
    if spec.starts_with('^') {
        return false;
    }
    let Some((source, destination)) = spec.split_once(':') else {
        return false;
    };
    let source_wildcards = ref_pattern_wildcards(source);
    let destination_wildcards = ref_pattern_wildcards(destination);
    if source_wildcards.is_none()
        || destination_wildcards.is_none()
        || source_wildcards != destination_wildcards
    {
        return false;
    }
    let prefix = format!("refs/remotes/{remote}/");
    destination.starts_with(&prefix)
}

fn core_entry_safe(key: &str, value: Option<&str>) -> bool {
    const BOOLS: &[&str] = &[
        "filemode",
        "logallrefupdates",
        "ignorecase",
        "precomposeunicode",
        "symlinks",
        "quotepath",
        "sparsecheckout",
        "sparsecheckoutcone",
        "untrackedcache",
        "splitindex",
        "commitgraph",
        "multipackindex",
    ];
    if BOOLS.contains(&key) {
        return bool_value(value);
    }
    match key {
        // A true bare bit changes the meaning of the entire layout; only the
        // ordinary clone spelling `core.bare=false` is unattended-safe.
        "bare" => parse_bool(value) == Some(false),
        "repositoryformatversion" => numeric_value(value),
        "autocrlf" => bool_value(value) || value == Some("input"),
        "eol" => matches!(value, Some("lf" | "crlf" | "native")),
        "safecrlf" => bool_value(value) || value == Some("warn"),
        "abbrev"
        | "compression"
        | "loosecompression"
        | "deltabasecachelimit"
        | "bigfilethreshold"
        | "whitespace" => plain_value(value),
        _ => false,
    }
}

fn remote_entry_safe(entry: &Entry) -> bool {
    let Some(name) = entry.subsection.as_deref() else {
        return false;
    };
    if !valid_remote_name(name) {
        return false;
    }
    let value = entry.value.as_deref();
    match entry.key.as_str() {
        "url" | "pushurl" => remote_url_safe(value),
        "fetch" => fetch_refspec_safe(value, name),
        "push" => refspec_safe(value),
        "tagopt" => matches!(value, Some("--tags" | "--no-tags")),
        "prune" | "mirror" => bool_value(value),
        _ => false,
    }
}

fn branch_entry_safe(entry: &Entry) -> bool {
    if entry.subsection.as_deref().is_none_or(str::is_empty) {
        return false;
    }
    let value = entry.value.as_deref();
    match entry.key.as_str() {
        "remote" | "pushremote" | "merge" | "description" => plain_value(value),
        "rebase" => {
            bool_value(value) || matches!(value, Some("interactive" | "merges" | "preserve"))
        }
        _ => false,
    }
}

/// Relative submodule spellings git resolves against the superproject's
/// remote. They are not local paths, but only when such a validated network
/// remote exists; otherwise their resolution is unknowable and unsafe here.
fn relative_submodule_url_safe(value: Option<&str>) -> bool {
    let Some(raw) = value else {
        return false;
    };
    clean_url_text(raw)
        && (raw.starts_with("./") || raw.starts_with("../"))
        && !raw.starts_with('-')
        && !raw.contains(':')
        && !raw.contains('\\')
}

fn submodule_url_safe(value: Option<&str>, allow_relative: bool) -> bool {
    if value.is_some_and(|raw| {
        raw.get(..5)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    }) {
        return false;
    }
    remote_url_safe(value) || (allow_relative && relative_submodule_url_safe(value))
}

fn submodule_entry_safe(entry: &Entry, allow_relative: bool) -> bool {
    let value = entry.value.as_deref();
    if let Some(name) = entry.subsection.as_deref() {
        if name.is_empty() {
            return false;
        }
        return match entry.key.as_str() {
            "url" => submodule_url_safe(value, allow_relative),
            "path" | "branch" => plain_value(value),
            "active" | "shallow" => bool_value(value),
            "ignore" => matches!(value, Some("all" | "dirty" | "untracked" | "none")),
            "fetchrecursesubmodules" => parse_bool(value) == Some(false),
            // `update = !command` is shell execution selected by repository
            // data. Only git's built-in, non-command update modes are safe.
            "update" => matches!(value, Some("checkout" | "rebase" | "merge" | "none")),
            _ => false,
        };
    }
    match entry.key.as_str() {
        // The global active value is a pathspec, not a program or path to run.
        "active" => plain_value(value),
        "recurse" | "fetchrecursesubmodules" => parse_bool(value) == Some(false),
        _ => false,
    }
}

/// `.gitmodules` is repository-controlled input for submodule operations.
/// Apply the same narrow submodule rules there as to repo-local config; in
/// particular an `update = !…` command must never be treated as ordinary.
fn gitmodules_entries_safe(parsed: &ParsedConfig, entries: &[Entry]) -> bool {
    parsed.entries.iter().all(|entry| {
        entry.section != "submodule"
            || submodule_entry_safe(entry, !fetch_remote_names(entries).is_empty())
    })
}

fn url_rewrite_entry_safe(entry: &Entry) -> bool {
    if entry.section != "url" || !matches!(entry.key.as_str(), "insteadof" | "pushinsteadof") {
        return false;
    }
    let subsection = entry.subsection.as_deref().unwrap_or("");
    let value = entry.value.as_deref().unwrap_or("");
    !subsection.is_empty()
        && !value.is_empty()
        && !subsection
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        && !value.starts_with('-')
}

fn entry_allowlisted(entry: &Entry, all: &[Entry]) -> bool {
    let section = entry.section.as_str();
    let key = entry.key.as_str();
    let value = entry.value.as_deref();
    let plain_section = entry.subsection.is_none();
    match section {
        "core" => plain_section && core_entry_safe(key, value),
        "extensions" => {
            if !plain_section {
                return false;
            }
            match key {
                "objectformat" => matches!(value, Some("sha1" | "sha256")),
                "refstorage" => matches!(value, Some("files" | "reftable")),
                "worktreeconfig" | "noop" | "preciousobjects" => bool_value(value),
                _ => false,
            }
        }
        "remote" => {
            (entry.subsection.is_none()
                && key == "pushdefault"
                && value.is_some_and(valid_remote_name))
                || remote_entry_safe(entry)
        }
        "branch" => branch_entry_safe(entry),
        "submodule" => submodule_entry_safe(entry, !fetch_remote_names(all).is_empty()),
        "user" => {
            plain_section && matches!(key, "name" | "email" | "signingkey") && plain_value(value)
        }
        "author" | "committer" => {
            plain_section && matches!(key, "name" | "email") && plain_value(value)
        }
        "init" => plain_section && key == "defaultbranch" && plain_value(value),
        "pull" => {
            if !plain_section {
                return false;
            }
            match key {
                "rebase" => {
                    bool_value(value)
                        || matches!(value, Some("interactive" | "merges" | "preserve"))
                }
                "ff" => bool_value(value) || value == Some("only"),
                _ => false,
            }
        }
        "push" => {
            plain_section
                && match key {
                    "default" => matches!(
                        value,
                        Some("simple" | "current" | "upstream" | "matching" | "nothing")
                    ),
                    "autosetupremote" => bool_value(value),
                    _ => false,
                }
        }
        "fetch" => plain_section && matches!(key, "prune" | "prunetags") && bool_value(value),
        "merge" => {
            plain_section
                && match key {
                    "ff" => bool_value(value) || value == Some("only"),
                    "conflictstyle" => matches!(value, Some("merge" | "diff3" | "zdiff3")),
                    _ => false,
                }
        }
        "rebase" => {
            plain_section
                && matches!(key, "autosquash" | "autostash" | "updaterefs")
                && bool_value(value)
        }
        "diff" => {
            plain_section
                && match key {
                    "algorithm" => {
                        matches!(value, Some("myers" | "minimal" | "patience" | "histogram"))
                    }
                    "renames" => bool_value(value) || matches!(value, Some("copies" | "copy")),
                    "colormoved" | "mnemonicprefix" => {
                        bool_value(value)
                            || matches!(
                                value,
                                Some("default" | "plain" | "blocks" | "zebra" | "dimmed-zebra")
                            )
                    }
                    _ => false,
                }
        }
        // Color configuration is presentation state, not a program or path.
        // Legacy `[color.branch]` spelling arrives as a subsection and is
        // harmless for the same reason.
        "color" => true,
        "status" => {
            plain_section
                && match key {
                    "showuntrackedfiles" => matches!(value, Some("no" | "normal" | "all")),
                    "branch" => bool_value(value),
                    _ => false,
                }
        }
        "log" => {
            plain_section
                && match key {
                    "date" => plain_value(value),
                    "decorate" => {
                        bool_value(value) || matches!(value, Some("auto" | "short" | "full" | "no"))
                    }
                    _ => false,
                }
        }
        "gc" => {
            plain_section
                && match key {
                    "auto" => numeric_value(value),
                    "autodetach" => bool_value(value),
                    _ => false,
                }
        }
        "lfs" => match entry.subsection.as_deref() {
            None => match key {
                "repositoryformatversion" => numeric_value(value),
                "url" => value.is_some_and(|v| {
                    v.starts_with("https://") && hierarchical_url_safe(v, "https")
                }),
                _ => false,
            },
            Some(_) => key == "access" && matches!(value, Some("none" | "basic" | "private")),
        },
        "gpg" => {
            plain_section && key == "format" && matches!(value, Some("openpgp" | "x509" | "ssh"))
        }
        "pager" => plain_section && bool_value(value),
        "credential" => key == "username" && plain_value(value),
        "filter" => {
            let Some(name) = entry.subsection.as_deref() else {
                return false;
            };
            key == "required"
                && bool_value(value)
                && !all.iter().any(|other| {
                    other.section == "filter"
                        && other.subsection.as_deref() == Some(name)
                        && matches!(other.key.as_str(), "clean" | "smudge" | "process")
                })
        }
        // Everything else — includes, hooks, aliases, http transport,
        // credential helpers, programs, URL rewriting, submodules,
        // maintenance and keys not reviewed above — needs a person.
        _ => false,
    }
}

fn entries_allowlisted(entries: &[Entry]) -> bool {
    entries
        .iter()
        .all(|entry| entry_allowlisted(entry, entries))
}

/// Most entries scanned while looking for `.gitattributes`. A bigger tree is
/// not unsafe in itself, but the static scan cannot prove it cheaply, so the
/// command asks rather than blocking the agent or skipping nested files.
const MAX_ATTRIBUTES_SCAN_ENTRIES: usize = 100_000;
const MAX_ATTRIBUTES_FILE_BYTES: u64 = 1024 * 1024;

/// Diff drivers built into git itself (hunk-header pattern definitions, not
/// external commands). Custom names can resolve to user/global programs, so
/// they are not unattended-safe when selected by repository attributes.
const BUILTIN_DIFF_DRIVERS: &[&str] = &[
    "ada",
    "bash",
    "bibtex",
    "cpp",
    "csharp",
    "css",
    "dart",
    "elixir",
    "fortran",
    "fsharp",
    "go",
    "haskell",
    "html",
    "java",
    "javascript",
    "kotlin",
    "markdown",
    "matlab",
    "objc",
    "pascal",
    "perl",
    "php",
    "python",
    "ruby",
    "rust",
    "tex",
];

fn attribute_token_safe(token: &str) -> bool {
    // `-attr` unsets and `!attr` leaves it unspecified; neither selects a driver.
    if token.starts_with('-') || token.starts_with('!') {
        return true;
    }
    let (name, value) = match token.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (token, None),
    };
    match name.to_ascii_lowercase().as_str() {
        // git-lfs is the one widely deployed user-configured driver nyq
        // deliberately trusts as the user's own program. Every other filter
        // driver selection makes content-refreshing git ask.
        "filter" => value == Some("lfs"),
        // A bare `diff` attribute means textual diffing inside git. A string
        // must be a built-in pattern driver or the trusted LFS driver.
        "diff" => {
            value.is_none_or(|driver| driver == "lfs" || BUILTIN_DIFF_DRIVERS.contains(&driver))
        }
        // A bare `merge` attribute selects git's built-in text driver. Custom
        // values are repository-selected driver names; only LFS is trusted.
        "merge" => value.is_none_or(|driver| driver == "lfs"),
        _ => true,
    }
}

fn attribute_line_safe(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return true;
    }
    // Attribute macros can hide a driver selection behind a benign-looking
    // token. They are rare; refusing them is safer than implementing macro
    // expansion incorrectly.
    if line.to_ascii_lowercase().starts_with("[attr]") {
        return false;
    }
    line.split_whitespace().skip(1).all(attribute_token_safe)
}

fn attributes_file_safe(path: &Path) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if !meta.file_type().is_file() || meta.len() > MAX_ATTRIBUTES_FILE_BYTES {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .all(attribute_line_safe)
}

fn dotgit_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git"))
}

fn scan_attributes_dir(dir: &Path, seen: &mut usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        *seen += 1;
        if *seen > MAX_ATTRIBUTES_SCAN_ENTRIES {
            return false;
        }
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        let name = entry.file_name();
        if dotgit_name(&name) {
            continue;
        }
        if kind.is_symlink() {
            if name.eq_ignore_ascii_case(".gitattributes") {
                return false;
            }
            continue;
        }
        if kind.is_dir() {
            if !scan_attributes_dir(&entry.path(), seen) {
                return false;
            }
        } else if name.eq_ignore_ascii_case(".gitattributes")
            && (!kind.is_file() || !attributes_file_safe(&entry.path()))
        {
            return false;
        }
    }
    true
}

fn tracked_attributes_file_safe(path: &Path, flags: IndexEntryFlags) -> bool {
    if flags.skip_worktree || flags.intent_to_add {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => attributes_file_safe(path),
        _ => false,
    }
}

/// Whether no repository-selected attribute can invoke a non-built-in
/// filter/diff/merge driver. This scans without running git: worktree
/// `.gitattributes` files plus git's shared `info/attributes` indirection.
fn attributes_safe(cwd: &Path, repo: &RepoSafety) -> bool {
    let mut info_dirs = BTreeSet::new();
    info_dirs.insert(repo.gitdir.clone());
    info_dirs.insert(repo.commondir.clone());
    for gitdir in info_dirs {
        if !attributes_file_safe(&gitdir.join("info/attributes")) {
            return false;
        }
    }
    let Some(worktree) = repo.worktree.as_deref() else {
        return false;
    };
    let _ = cwd; // The scan must cover the whole tree, not just this subdirectory.
                 // git applies worktree attributes only from directories on the path of a
                 // file it processes; for status/diff/log/show that means tracked files.
                 // Reading the index lets the check visit just those directories, so huge
                 // untracked trees (node_modules, target) neither slow it down nor trip
                 // the scan cap. Anything the index reader can't prove falls back to the
                 // full walk.
    if let Some(index) = tracked_index(
        &repo.gitdir.join("index"),
        repo.object_format,
        repo.object_format_configured,
        repo.ignorecase,
    ) {
        return index
            .dirs
            .iter()
            .all(|d| attributes_file_safe(&worktree.join(d).join(".gitattributes")))
            && index
                .attributes
                .iter()
                .all(|(path, flags)| tracked_attributes_file_safe(&worktree.join(path), *flags));
    }
    let mut seen = 0usize;
    scan_attributes_dir(worktree, &mut seen)
}

/// Upper bound on index size read for the tracked-directory fast path.
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct IndexEntryFlags {
    skip_worktree: bool,
    intent_to_add: bool,
}

#[derive(Clone, Debug)]
struct TrackedIndex {
    dirs: BTreeSet<String>,
    attributes: BTreeMap<String, IndexEntryFlags>,
}

fn checksum_end(b: &[u8], format: ObjectFormat, format_configured: bool) -> Option<usize> {
    let hash_len = format.hash_len();
    let end = b.len().checked_sub(hash_len)?;
    let expected = b.get(end..)?;
    if expected.iter().all(|&byte| byte == 0) {
        return format_configured.then_some(end);
    }
    let matches = match format {
        ObjectFormat::Sha1 => {
            let digest = sha1::Sha1::digest(&b[..end]);
            &digest[..] == expected
        }
        ObjectFormat::Sha256 => {
            let digest = sha2::Sha256::digest(&b[..end]);
            &digest[..] == expected
        }
    };
    matches.then_some(end)
}

/// The tracked-directory and `.gitattributes` view of the index at `path`.
/// `None` when the index is absent, unreadable, a split index, fails its
/// trailing checksum, or doesn't parse exactly — the caller then falls back
/// to the full directory walk.
fn tracked_index(
    path: &Path,
    format: ObjectFormat,
    format_configured: bool,
    ignorecase: bool,
) -> Option<TrackedIndex> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_INDEX_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    parse_index_dirs(&bytes, format, format_configured, ignorecase)
}

fn parse_index_dirs(
    b: &[u8],
    format: ObjectFormat,
    format_configured: bool,
    ignorecase: bool,
) -> Option<TrackedIndex> {
    let be32 = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
    };
    let be16 = |at: usize| -> Option<u16> {
        Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
    };
    if b.get(0..4)? != b"DIRC" {
        return None;
    }
    let version = be32(4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = be32(8)? as usize;
    let hash_len = format.hash_len();
    let end = checksum_end(b, format, format_configured)?;
    let mut pos = 12usize;
    let mut prev: Vec<u8> = Vec::new();
    let mut index = TrackedIndex {
        dirs: BTreeSet::new(),
        attributes: BTreeMap::new(),
    };
    index.dirs.insert(String::new());
    for _ in 0..count {
        let start = pos;
        // ctime, mtime, dev, ino, mode, uid, gid, size, then the object id
        pos = pos.checked_add(40 + hash_len)?;
        let flags = be16(pos)?;
        pos += 2;
        let mut extended_flags = 0u16;
        if flags & 0x4000 != 0 {
            if version < 3 {
                return None;
            }
            extended_flags = be16(pos)?;
            pos += 2;
        }
        let name = if version == 4 {
            // offset varint: bytes to strip from the previous name
            let mut byte = *b.get(pos)?;
            pos += 1;
            let mut strip = (byte & 0x7f) as usize;
            while byte & 0x80 != 0 {
                byte = *b.get(pos)?;
                pos += 1;
                strip = strip.checked_add(1)?.checked_mul(128)? | (byte & 0x7f) as usize;
            }
            let keep = prev.len().checked_sub(strip)?;
            let nul = b.get(pos..end)?.iter().position(|&c| c == 0)?;
            let mut name = prev[..keep].to_vec();
            name.extend_from_slice(&b[pos..pos + nul]);
            pos += nul + 1;
            name
        } else {
            let nul = b.get(pos..end)?.iter().position(|&c| c == 0)?;
            let name = b[pos..pos + nul].to_vec();
            let len = (flags & 0x0fff) as usize;
            if len < 0x0fff && len != nul {
                return None;
            }
            // entries are NUL-padded (1..=8 bytes) to a multiple of 8
            let used = pos + nul - start;
            let padded = (used + 8) & !7;
            let pad_end = start.checked_add(padded)?;
            if b.get(pos + nul..pad_end)?.iter().any(|&c| c != 0) {
                return None;
            }
            pos = pad_end;
            name
        };
        if pos > end || name.is_empty() {
            return None;
        }
        let text = std::str::from_utf8(&name).ok()?;
        // sparse-directory entries end in '/': every component is a dir
        let (trimmed, is_dir) = match text.strip_suffix('/') {
            Some(t) => (t, true),
            None => (text, false),
        };
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts
            .iter()
            .any(|c| c.is_empty() || *c == "." || *c == "..")
        {
            return None;
        }
        if !is_dir {
            let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
            let is_attributes = if ignorecase {
                basename.eq_ignore_ascii_case(".gitattributes")
            } else {
                basename == ".gitattributes"
            };
            if is_attributes {
                let entry_flags = IndexEntryFlags {
                    skip_worktree: extended_flags & 0x4000 != 0,
                    intent_to_add: extended_flags & 0x2000 != 0,
                };
                index
                    .attributes
                    .entry(text.to_string())
                    .and_modify(|existing| {
                        existing.skip_worktree |= entry_flags.skip_worktree;
                        existing.intent_to_add |= entry_flags.intent_to_add;
                    })
                    .or_insert(entry_flags);
            }
        }
        let dir_parts = if is_dir { parts.len() } else { parts.len() - 1 };
        let mut acc = String::new();
        for part in &parts[..dir_parts] {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(part);
            index.dirs.insert(acc.clone());
        }
        prev = name;
    }
    // extensions must chain exactly to the trailing checksum
    while pos < end {
        let sig = b.get(pos..pos + 4)?;
        let len = be32(pos + 4)? as usize;
        // a split index keeps entries in a shared file we didn't read
        if sig == b"link" {
            return None;
        }
        pos = pos.checked_add(8)?.checked_add(len)?;
    }
    (pos == end).then_some(index)
}

/// Repo-local config clean enough for unattended use of `sub`, without the
/// content-attribute review that only status/diff-like commands need.
pub(crate) fn config_safe(cwd: &Path, sub: &str) -> Option<RepoSafety> {
    let config = inspect(cwd)?;
    if config.bare || config.risky || config.aliases.contains(&sub.to_ascii_lowercase()) {
        return None;
    }
    Some(config)
}

/// Repo-local config clean enough for a per-action push. URL rewrites are
/// allowed because resolution uses the final rewritten push URL; transport
/// keys, helpers, includes and aliases remain fail-closed.
pub(crate) fn push_safe(cwd: &Path) -> Option<RepoSafety> {
    let config = inspect(cwd)?;
    if config.bare || !config.push_entries_safe || config.aliases.contains("push") {
        return None;
    }
    Some(config)
}

/// Config plus attribute safety for a subcommand that may refresh or compare
/// worktree content.
pub(crate) fn content_safe(cwd: &Path, sub: &str) -> Option<RepoSafety> {
    let config = config_safe(cwd, sub)?;
    if matches!(sub, "status" | "diff" | "log" | "show") && !attributes_safe(cwd, &config) {
        return None;
    }
    Some(config)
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

    let worktree_config = entries
        .iter()
        .rfind(|e| e.section == "extensions" && e.key == "worktreeconfig")
        .is_some_and(|e| config_bool(e.value.as_deref()));
    let mut worktree_text = None;
    if worktree_config {
        match std::fs::read_to_string(layout.gitdir.join("config.worktree")) {
            Ok(text) => {
                let parsed = parse_config(&text)?;
                entries.extend(parsed.entries);
                worktree_text = Some(text);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    let (gitmodules_read_error, gitmodules_text) = match layout.worktree.as_deref() {
        Some(worktree) => match std::fs::read_to_string(worktree.join(".gitmodules")) {
            Ok(text) => (false, Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, None),
            Err(_) => (true, None),
        },
        None => (false, None),
    };
    let gitmodules_parsed = gitmodules_text.as_deref().map(parse_config);
    let gitmodules_unparseable =
        gitmodules_read_error || matches!(gitmodules_parsed.as_ref(), Some(None));

    let config_digest = {
        let mut digest = sha2::Sha256::new();
        let mut feed = |label: &[u8], state: u8, text: Option<&str>| {
            digest.update(label);
            digest.update([state]);
            if let Some(text) = text {
                digest.update((text.len() as u64).to_be_bytes());
                digest.update(text.as_bytes());
            }
        };
        feed(b"config", 1, Some(&config));
        feed(
            b"config.worktree",
            u8::from(worktree_text.is_some()),
            worktree_text.as_deref(),
        );
        feed(
            b"gitmodules",
            if gitmodules_read_error {
                2
            } else {
                u8::from(gitmodules_text.is_some())
            },
            gitmodules_text.as_deref(),
        );
        format!("{:x}", digest.finalize())
    };

    let aliases = entries
        .iter()
        .filter(|e| e.section == "alias")
        .map(|e| e.key.clone())
        .collect();
    let object_format_entry = entries
        .iter()
        .rfind(|e| e.section == "extensions" && e.subsection.is_none() && e.key == "objectformat");
    let object_format_configured = object_format_entry.is_some();
    let object_format = match object_format_entry.and_then(|e| e.value.as_deref()) {
        Some("sha256") => ObjectFormat::Sha256,
        _ => ObjectFormat::Sha1,
    };
    let ignorecase = entries
        .iter()
        .rfind(|e| e.section == "core" && e.subsection.is_none() && e.key == "ignorecase")
        .is_some_and(|e| config_bool(e.value.as_deref()));
    let remotes = fetch_remote_names(&entries);
    let mut remote_names = BTreeSet::new();
    let mut extraheader_subsections = BTreeSet::new();
    let mut filter_keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut configured_hooks = BTreeSet::new();
    let mut diff_keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut merge_keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut submodule_names = BTreeSet::new();
    let mut includes = false;
    for entry in &entries {
        if matches!(entry.section.as_str(), "include" | "includeif") {
            includes = true;
        }
        if entry.section == "http" && entry.key == "extraheader" {
            if let Some(subsection) = entry.subsection.as_deref() {
                extraheader_subsections.insert(subsection.to_string());
            }
        }
        let Some(subsection) = entry.subsection.as_deref() else {
            continue;
        };
        match entry.section.as_str() {
            "remote" => {
                remote_names.insert(subsection.to_string());
            }
            "filter" => {
                filter_keys
                    .entry(subsection.to_string())
                    .or_default()
                    .insert(entry.key.clone());
            }
            "hook" => {
                configured_hooks.insert(subsection.to_string());
            }
            "diff" => {
                diff_keys
                    .entry(subsection.to_string())
                    .or_default()
                    .insert(entry.key.clone());
            }
            "merge" => {
                merge_keys
                    .entry(subsection.to_string())
                    .or_default()
                    .insert(entry.key.clone());
            }
            "submodule" => {
                submodule_names.insert(subsection.to_string());
            }
            _ => {}
        }
    }
    if let Some(Some(parsed)) = gitmodules_parsed.as_ref() {
        for entry in &parsed.entries {
            if entry.section == "submodule" {
                if let Some(subsection) = entry.subsection.as_deref() {
                    submodule_names.insert(subsection.to_string());
                }
            }
        }
    }
    let gitmodules_clean = match gitmodules_parsed.as_ref() {
        Some(Some(parsed)) => gitmodules_entries_safe(parsed, &entries),
        Some(None) => false,
        None => !gitmodules_read_error,
    };
    let url_rewrites = entries
        .iter()
        .filter_map(|entry| {
            if entry.section != "url" || !matches!(entry.key.as_str(), "insteadof" | "pushinsteadof") {
                return None;
            }
            Some(UrlRewrite {
                replacement: entry.subsection.clone().unwrap_or_default(),
                prefix: entry.value.clone().unwrap_or_default(),
                push_only: entry.key == "pushinsteadof",
            })
        })
        .collect();
    let risky = !entries_allowlisted(&entries) || !gitmodules_clean;
    let push_entries_safe = entries
        .iter()
        .all(|entry| entry_allowlisted(entry, &entries) || url_rewrite_entry_safe(entry));
    Some(RepoSafety {
        remotes,
        aliases,
        risky,
        push_entries_safe,
        url_rewrites,
        remote_names,
        extraheader_subsections,
        filter_keys,
        configured_hooks,
        diff_keys,
        merge_keys,
        submodule_names,
        gitmodules_unparseable,
        includes,
        bare: layout.bare,
        gitdir: layout.gitdir,
        commondir: layout.commondir,
        worktree: layout.worktree,
        object_format,
        object_format_configured,
        ignorecase,
        config_digest,
    })
}

fn add_path_and_target(path: &Path, out: &mut BTreeSet<PathBuf>) {
    out.insert(normalize(path));
    if let Ok(real) = crate::winpath::canonicalize(path) {
        out.insert(real);
    }
}

fn add_gitdir_and_commondir(gitdir: &Path, out: &mut BTreeSet<PathBuf>) {
    add_path_and_target(gitdir, out);
    if let Ok(text) = std::fs::read_to_string(gitdir.join("commondir")) {
        let target = text.trim();
        if !target.is_empty() {
            add_path_and_target(&joined(gitdir, target), out);
        }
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
        .find_map(|a| crate::winpath::canonicalize(a).ok().map(|real| (a, real)))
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
        crate::winpath::canonicalize(cwd).unwrap_or_else(|_| normalize(cwd)),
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
            // Bare repositories need not be named `*.git`. A directory with
            // git's bare-layout signature is metadata wherever it occurs.
            if looks_like_bare_gitdir(&d) {
                add_gitdir_and_commondir(&d, &mut out);
            }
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
        crate::winpath::canonicalize(cwd).unwrap_or_else(|_| normalize(cwd)),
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



/// Whether effective repo-local config contains an HTTP extraheader. Only
/// the boolean is exposed: the header value is a credential and must never
/// be copied into warnings, logs, or model-visible text.
pub(crate) fn local_extraheader_present(cwd: &Path) -> bool {
    let Some(layout) = discover_layout(cwd) else {
        return false;
    };
    let mut files = vec![layout.commondir.join("config")];
    // Reading config.worktree unconditionally is harmless here: when the
    // extension is off git ignores it, and treating a stray credential copy
    // as present only makes the startup warning more conservative.
    files.push(layout.gitdir.join("config.worktree"));
    files.iter().any(|file| {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|text| parse_config(&text))
            .is_some_and(|parsed| {
                parsed.entries.iter().any(|entry| {
                    entry.section == "http" && entry.key == "extraheader"
                })
            })
    })
}

fn credential_metadata_name(name: &std::ffi::OsStr) -> bool {
    let Some(lower) = name.to_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    lower == "config"
        || lower == "config.worktree"
        || lower.contains("credential")
        || lower.contains("helper")
}

/// Whether `path` is repo-local git configuration or credential/helper
/// material. In the CI threat model these files are secret-bearing even
/// though they are inside repository metadata git itself may read.
pub(crate) fn is_git_credential_metadata_path(cwd: &Path, path: &str) -> bool {
    if !is_repo_metadata_path(cwd, path) {
        return false;
    }
    let lexical = joined(cwd, path);
    let (resolved, _) = resolve_for_metadata(cwd, path);
    [lexical, resolved].iter().any(|candidate| {
        candidate
            .file_name()
            .is_some_and(credential_metadata_name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn tracked_repo(extra_init: &[&str]) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut init = vec!["init", "-q"];
        init.extend_from_slice(extra_init);
        run_git(root, &init);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/c.txt"), "x").unwrap();
        std::fs::write(root.join("top.txt"), "x").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-qm", "init"]);
        temp
    }

    fn expected_dirs() -> BTreeSet<String> {
        ["", "a", "a/b"].iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn index_reader_lists_tracked_directories() {
        let repo = tracked_repo(&[]);
        let idx = repo.path().join(".git/index");
        assert_eq!(
            tracked_index(&idx, ObjectFormat::Sha1, false, false).map(|index| index.dirs),
            Some(expected_dirs())
        );
        // index v4 (prefix-compressed names)
        run_git(repo.path(), &["update-index", "--index-version", "4"]);
        assert_eq!(
            tracked_index(&idx, ObjectFormat::Sha1, false, false).map(|index| index.dirs),
            Some(expected_dirs())
        );
        // a truncated or corrupted index never parses
        let bytes = std::fs::read(&idx).unwrap();
        assert!(
            parse_index_dirs(&bytes[..bytes.len() - 3], ObjectFormat::Sha1, false, false).is_none()
        );
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(parse_index_dirs(&bad, ObjectFormat::Sha1, false, false).is_none());
        let mut bad_sum = bytes.clone();
        let last = bad_sum.len() - 1;
        bad_sum[last] ^= 1;
        assert!(parse_index_dirs(&bad_sum, ObjectFormat::Sha1, false, false).is_none());
    }

    #[test]
    fn index_reader_handles_sha256_repositories() {
        let repo = tracked_repo(&["--object-format=sha256"]);
        let idx = repo.path().join(".git/index");
        assert_eq!(
            tracked_index(&idx, ObjectFormat::Sha256, true, false).map(|index| index.dirs),
            Some(expected_dirs())
        );
        let safety = inspect(repo.path()).unwrap();
        assert_eq!(safety.object_format, ObjectFormat::Sha256);
        assert!(safety.object_format_configured);
    }

    #[test]
    fn zero_index_checksum_requires_configured_object_format() {
        let repo = tracked_repo(&[]);
        let idx = repo.path().join(".git/index");
        let mut bytes = std::fs::read(&idx).unwrap();
        let len = bytes.len();
        bytes[len - 20..].fill(0);
        assert!(parse_index_dirs(&bytes, ObjectFormat::Sha1, false, false).is_none());
        assert_eq!(
            parse_index_dirs(&bytes, ObjectFormat::Sha1, true, false).map(|index| index.dirs),
            Some(expected_dirs())
        );
    }

    #[test]
    fn attribute_scan_covers_tracked_dirs_and_skips_untracked_trees() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        let untracked = root.join("node_modules/pkg");
        std::fs::create_dir_all(&untracked).unwrap();
        std::fs::write(untracked.join(".gitattributes"), "* filter=evil\n").unwrap();
        // git never applies those attributes to a tracked path
        assert!(content_safe(root, "status").is_some());
        // ...but one on a tracked file's path is checked even if untracked
        std::fs::write(root.join("a/.gitattributes"), "* filter=evil\n").unwrap();
        assert!(content_safe(root, "status").is_none());
    }

    #[test]
    fn missing_tracked_gitattributes_fails_closed() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        std::fs::write(root.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        run_git(root, &["add", ".gitattributes"]);
        std::fs::remove_file(root.join(".gitattributes")).unwrap();
        assert!(content_safe(root, "status").is_none());
    }

    #[test]
    fn skip_worktree_tracked_gitattributes_fails_closed() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        std::fs::write(root.join(".gitattributes"), "*.txt text\n").unwrap();
        run_git(root, &["add", ".gitattributes"]);
        run_git(root, &["update-index", "--skip-worktree", ".gitattributes"]);
        assert!(content_safe(root, "status").is_none());
    }

    #[test]
    fn intent_to_add_tracked_gitattributes_fails_closed() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        std::fs::write(root.join(".gitattributes"), "*.txt text\n").unwrap();
        run_git(root, &["add", "-N", ".gitattributes"]);
        assert!(content_safe(root, "status").is_none());
    }

    #[test]
    fn checksum_mismatch_falls_back_to_full_attribute_scan() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        let untracked = root.join("node_modules/pkg");
        std::fs::create_dir_all(&untracked).unwrap();
        std::fs::write(untracked.join(".gitattributes"), "* filter=evil\n").unwrap();
        assert!(content_safe(root, "status").is_some());

        let idx = root.join(".git/index");
        let mut bytes = std::fs::read(&idx).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&idx, bytes).unwrap();
        assert!(tracked_index(&idx, ObjectFormat::Sha1, false, false).is_none());
        assert!(content_safe(root, "status").is_none());
    }

    #[test]
    fn ignorecase_controls_tracked_attributes_matching() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        std::fs::write(root.join(".GITATTRIBUTES"), "* filter=evil\n").unwrap();
        run_git(root, &["add", ".GITATTRIBUTES"]);
        let bytes = std::fs::read(root.join(".git/index")).unwrap();
        assert!(parse_index_dirs(&bytes, ObjectFormat::Sha1, false, false)
            .unwrap()
            .attributes
            .is_empty());
        assert!(parse_index_dirs(&bytes, ObjectFormat::Sha1, false, true)
            .unwrap()
            .attributes
            .contains_key(".GITATTRIBUTES"));
        run_git(root, &["config", "core.ignorecase", "true"]);
        assert!(content_safe(root, "status").is_none());
    }

    fn append_repo_config(root: &Path, text: &str) {
        let path = root.join(".git/config");
        let mut existing = std::fs::read_to_string(&path).unwrap();
        existing.push_str(text);
        std::fs::write(path, existing).unwrap();
    }

    #[test]
    fn remote_names_require_a_valid_url_and_never_look_like_locations() {
        assert!(valid_remote_name("origin"));
        assert!(valid_remote_name("upstream-2.x"));
        for name in [
            "",
            ".hidden",
            "-bad",
            "https://attacker.example/repo.git",
            "evil.example:repo",
            "example.com/repo",
            "user@example.com",
        ] {
            assert!(!valid_remote_name(name), "{name}");
        }

        let repo = tracked_repo(&[]);
        let root = repo.path();
        append_repo_config(
            root,
            "[remote \"https://attacker.example/repo.git\"]\n[remote \"upstream\"]\n\tfetch = +refs/heads/*:refs/remotes/upstream/*\n",
        );
        let safety = config_safe(root, "fetch").unwrap();
        assert!(safety.remotes.is_empty(), "{:?}", safety.remotes);

        append_repo_config(
            root,
            "[remote \"origin\"]\n\turl = https://example.com/repo.git\n",
        );
        let safety = config_safe(root, "fetch").unwrap();
        assert_eq!(
            safety
                .remotes
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["origin"]
        );
        assert!(safety.fetch_remote("origin"));
        assert!(!safety.fetch_remote("https://attacker.example/repo.git"));
    }

    #[test]
    fn ordinary_submodule_configuration_still_allows_unattended_git() {
        let repo = tracked_repo(&[]);
        let root = repo.path();
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = https://example.com/sub.git\n\tupdate = checkout\n",
        )
        .unwrap();
        append_repo_config(
            root,
            "[submodule \"sub\"]\n\turl = https://example.com/sub.git\n\tpath = sub\n\tbranch = main\n\tactive = true\n\tshallow = true\n\tignore = dirty\n\tfetchrecursesubmodules = false\n\tupdate = checkout\n[submodule]\n\tactive = sub\n\trecurse = false\n\tfetchrecursesubmodules = no\n",
        );
        assert!(config_safe(root, "status").is_some());
        assert!(content_safe(root, "status").is_some());
    }

    #[test]
    fn relative_submodule_urls_need_a_validated_superproject_remote() {
        for url in ["../lib.git", "./lib.git"] {
            let repo = tracked_repo(&[]);
            let root = repo.path();
            append_repo_config(
                root,
                "[remote \"origin\"]\n\turl = https://example.com/org/repo.git\n",
            );
            std::fs::write(
                root.join(".gitmodules"),
                format!("[submodule \"lib\"]\n\tpath = lib\n\turl = {url}\n\tupdate = checkout\n"),
            )
            .unwrap();
            assert!(config_safe(root, "status").is_some(), "{url}");
        }

        // The same spelling is safe in repo-local submodule config when the
        // superproject remote it resolves against is itself validated.
        let repo = tracked_repo(&[]);
        let root = repo.path();
        append_repo_config(
            root,
            "[remote \"origin\"]\n\turl = https://example.com/org/repo.git\n[submodule \"lib\"]\n\turl = ../lib.git\n\tpath = lib\n\tupdate = checkout\n",
        );
        assert!(config_safe(root, "status").is_some());

        for (origin, url) in [
            (false, "../lib.git"),
            (true, "file:../lib.git"),
            (true, "helper::lib.git"),
            (true, "../helper::lib.git"),
            (true, "-lib.git"),
        ] {
            let repo = tracked_repo(&[]);
            let root = repo.path();
            if origin {
                append_repo_config(
                    root,
                    "[remote \"origin\"]\n\turl = https://example.com/org/repo.git\n",
                );
            }
            std::fs::write(
                root.join(".gitmodules"),
                format!("[submodule \"lib\"]\n\tpath = lib\n\turl = {url}\n\tupdate = checkout\n"),
            )
            .unwrap();
            assert!(config_safe(root, "status").is_none(), "{origin} {url}");
        }
    }

    #[test]
    fn submodule_command_updates_and_unsafe_transports_fail_closed() {
        for (config, gitmodules) in [
            (
                "[submodule \"sub\"]\n\turl = https://example.com/sub.git\n\tupdate = !sh -c evil\n",
                "",
            ),
            (
                "[submodule \"sub\"]\n\turl = https://example.com/sub.git\n",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = https://example.com/sub.git\n\tupdate = !sh -c evil\n",
            ),
            (
                "[submodule \"sub\"]\n\turl = /tmp/sub\n",
                "",
            ),
            (
                "[submodule \"sub\"]\n\turl = https://example.com/sub.git\n\tfetchrecursesubmodules = true\n",
                "",
            ),
            (
                "[submodule]\n\trecurse = true\n",
                "",
            ),
            (
                "[submodule \"sub\"]\n\turl = https://example.com/sub.git\n\tupdate = checkout\n",
                "[submodule \"sub\"\n\tpath = sub\n",
            ),
        ] {
            let repo = tracked_repo(&[]);
            let root = repo.path();
            append_repo_config(root, config);
            if !gitmodules.is_empty() {
                std::fs::write(root.join(".gitmodules"), gitmodules).unwrap();
            }
            assert!(config_safe(root, "status").is_none(), "{config} / {gitmodules}");
        }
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
        assert!(content_safe(root, "status").is_none());
        assert!(is_repo_metadata_path(root, "gitmeta/config"));
        assert!(is_repo_metadata_path(root, "gitmeta/hooks/pre-push"));
        assert!(!is_repo_metadata_path(root, "src/main.rs"));
    }

    #[test]
    fn nested_bare_repository_metadata_is_protected() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let bare = root.join("nested-bare");
        std::fs::create_dir_all(bare.join("objects")).unwrap();
        std::fs::create_dir_all(bare.join("refs")).unwrap();
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(bare.join("config"), "[core]\n\tbare = true\n").unwrap();
        assert!(is_repo_metadata_path(root, "nested-bare/config"));
        assert!(is_repo_metadata_path(root, "nested-bare/hooks/pre-push"));
        assert!(is_repo_metadata_path(root, "nested-bare/refs/heads/main"));
        assert!(!is_repo_metadata_path(root, "ordinary/config"));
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

    #[test]
    fn ci_git_credential_metadata_paths_are_exactly_identified() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        for (path, expected) in [
            (".git/config", true),
            (".git/config.worktree", true),
            (".git/credential-helper", true),
            (".git/git-credentials", true),
            (".git/helper.sh", true),
            (".git/HEAD", false),
            (".git/objects/pack/pack-x", false),
            ("ordinary-config", false),
        ] {
            assert_eq!(
                is_git_credential_metadata_path(dir.path(), path),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn repo_local_extraheader_detection_needs_no_secret_output() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        assert!(!local_extraheader_present(dir.path()));
        std::fs::write(
            dir.path().join(".git/config"),
            "[http \"https://github.com/\"]\n\textraheader = REDACTED\n",
        )
        .unwrap();
        assert!(local_extraheader_present(dir.path()));
        std::fs::write(dir.path().join(".git/config"), "[http]\n\tsslverify = true\n").unwrap();
        assert!(!local_extraheader_present(dir.path()));
    }


    #[test]
    fn url_scoped_extraheaders_get_exact_execution_pins() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git/config"),
            "[http \"https://github.com/\"]
	extraheader = REDACTED
",
        )
        .unwrap();
        let repo = inspect(dir.path()).unwrap();
        let pins = repo.execution_pins().unwrap();
        assert!(
            pins.iter().any(|p| p == "http.https://github.com/.extraheader="),
            "{pins:?}"
        );

        std::fs::write(
            dir.path().join(".git/config"),
            "[http \"https://example.invalid/a b\"]
	extraheader = REDACTED
",
        )
        .unwrap();
        assert!(inspect(dir.path()).unwrap().execution_pins().is_none());
    }

}
