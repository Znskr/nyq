//! Per-action git push resolution and hardened execution.
//!
//! Push is deliberately not a durable permission-grant shape. The approval
//! preview resolves the repository's push semantics once, execution resolves
//! them again, and any semantic difference refuses the push. The command that
//! runs is rebuilt from the final rewritten push URL, the exact source object
//! and normalized destination refs through the same config/environment pins as
//! nyq's internal git invocations.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::command_effect::Token;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PushSpec {
    pub source: String,
    pub source_oid: String,
    pub destination: String,
    pub force: bool,
    pub delete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PushApproval {
    Resolved(PushPlan),
    Unresolved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PushPlan {
    pub repo_cwd: PathBuf,
    pub gitdir: String,
    pub remote: String,
    pub url: String,
    pub specs: Vec<PushSpec>,
    pub options: Vec<String>,
}

impl PushPlan {
    /// User-facing semantic target. Credentials embedded in a remote URL are
    /// never shown; the unredacted URL is used only inside the rebuilt argv.
    pub(crate) fn display(&self) -> String {
        let mut out = format!(
            "resolved push target\n  repository: {}\n  remote: {}\n  url: {}",
            self.repo_cwd.display(),
            self.remote,
            redacted_url(&self.url)
        );
        for spec in &self.specs {
            let source = if spec.delete {
                "(delete)".to_string()
            } else {
                format!("{} ({})", spec.source, spec.source_oid)
            };
            out.push_str(&format!(
                "\n  update: {source} -> {}{}",
                spec.destination,
                if spec.force { " [forced]" } else { "" }
            ));
        }
        if !self.options.is_empty() {
            out.push_str(&format!("\n  options: {}", self.options.join(" ")));
        }
        out.push_str("\n  durable grant: none; approval runs only this resolved push");
        out
    }

    /// Rebuild the push as one shell command with git's environment and config
    /// pinned. POSIX shell quoting is exact; the cmd.exe fallback has no safe
    /// quoting contract, so pushes are refused there rather than re-parsed.
    pub(crate) fn hardened_shell_command(&self) -> Result<String> {
        if crate::sandbox::shell_is_cmd_fallback() {
            bail!("git push is refused when only the cmd.exe shell fallback is available");
        }
        let prepared = crate::gitrun::prepared(&self.repo_cwd, crate::gitrun::RepoPolicy::Required)?;
        let mut out = String::new();
        for key in &prepared.env_remove {
            if let Some(key) = key.to_str() {
                if shell_identifier(key) {
                    out.push_str("unset ");
                    out.push_str(key);
                    out.push_str("; ");
                }
            }
        }
        for (key, value) in &prepared.env {
            out.push_str(key);
            out.push('=');
            out.push_str(&shell_quote(value));
            out.push(' ');
        }
        out.push_str("git");
        for arg in &prepared.argv {
            out.push(' ');
            out.push_str(&shell_quote_os(arg)?);
        }
        out.push_str(" push");
        for option in &self.options {
            out.push(' ');
            out.push_str(&shell_quote(option));
        }
        out.push(' ');
        out.push_str(&shell_quote(&self.url));
        for spec in &self.specs {
            out.push(' ');
            let mut refspec = String::new();
            if spec.force {
                refspec.push('+');
            }
            if !spec.delete {
                refspec.push_str(&spec.source_oid);
            }
            refspec.push(':');
            refspec.push_str(&spec.destination);
            out.push_str(&shell_quote(&refspec));
        }
        Ok(out)
    }
}

fn shell_identifier(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn shell_quote_os(value: &OsStr) -> Result<String> {
    let Some(value) = value.to_str() else {
        bail!("a repository path is not valid Unicode; refusing to rebuild git push through the shell");
    };
    Ok(shell_quote(value))
}

fn redacted_url(url: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(url) {
        if parsed.username() != "" || parsed.password().is_some() {
            let _ = parsed.set_username("redacted");
            let _ = parsed.set_password(None);
        }
        return parsed.to_string();
    }
    // scp-like syntax: user@host:path. The userinfo position is not a secret
    // in normal use, but hosting providers sometimes place tokens there.
    if let Some((user, rest)) = url.split_once('@') {
        if !user.is_empty() && rest.contains(':') {
            return format!("redacted@{rest}");
        }
    }
    url.to_string()
}

fn git_query_raw(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut c = std::process::Command::new("git");
    c.current_dir(cwd)
        .arg("--no-pager")
        .arg("--no-optional-locks")
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_CONFIG_COUNT", "0");
    for key in crate::command_effect::git_unset_keys() {
        c.env_remove(key);
    }
    c.env("GIT_CONFIG_GLOBAL", crate::git_repo::null_device());
    let out = c.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim_end_matches(['\n', '\r']).to_string();
    (!text.is_empty()).then_some(text)
}

fn git_query(cwd: &Path, args: &[&str]) -> Option<String> {
    let text = git_query_raw(cwd, args)?;
    (!text.contains('\n')).then_some(text)
}

fn git_config(cwd: &Path, key: &str) -> Option<String> {
    git_query(cwd, &["config", "--get", key])
}

fn git_config_all(cwd: &Path, key: &str) -> Vec<String> {
    git_query_raw(cwd, &["config", "--get-all", key])
        .map(|v| v.lines().filter(|line| !line.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

fn valid_remote_url(url: &str) -> bool {
    if url.chars().any(char::is_control) || url.starts_with("ext::") || url.starts_with("file:") {
        return false;
    }
    url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("ssh://")
        || url.starts_with("git://")
        || (url.contains('@') && url.contains(':') && !url.starts_with('/'))
}

fn object_id(expr: &str, cwd: &Path) -> Option<String> {
    let oid = git_query(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{expr}^{{object}}"),
        ],
    )?;
    ((oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(oid)
}

fn normalize_branch_dest(expr: &str, cwd: &Path) -> Option<String> {
    // rev-parse's end-of-options marker is itself echoed by this output mode
    // on supported git versions, so fail closed for dash-leading expressions
    // instead of relying on it here.
    if expr.starts_with('-') {
        return None;
    }
    let full = git_query(cwd, &["rev-parse", "--symbolic-full-name", expr])?;
    full.starts_with("refs/").then_some(full)
}

fn valid_ref(reference: &str) -> bool {
    reference.starts_with("refs/")
        && !reference.contains("..")
        && !reference
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
}

fn program_base(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

/// Words of one standalone `git push` command. Dynamic shell expansion,
/// chaining, redirection and newline forms are deliberately not push plans;
/// they either remain ordinary shell commands or are handled by other rules.
fn push_words(cmd: &str) -> Option<Vec<String>> {
    let tokens = crate::command_effect::lex(cmd.trim())?;
    let mut words = Vec::new();
    for token in tokens {
        match token {
            Token::Word(w) if !w.dynamic => words.push(w.text),
            _ => return None,
        }
    }
    if words.len() < 2 || program_base(&words[0]) != "git" {
        return None;
    }
    let mut i = 1;
    while i < words.len() {
        match words[i].as_str() {
            "push" => return Some(words),
            "-C" => i += 2,
            "--no-pager" | "-P" | "--no-optional-locks" => i += 1,
            _ if words[i].starts_with("--git-dir") || words[i].starts_with("--work-tree") => {
                return Some(words)
            }
            _ => return None,
        }
    }
    None
}

/// True when `cmd` is exactly one standalone push invocation (not a chain).
pub(crate) fn is_push_command(cmd: &str) -> bool {
    push_words(cmd).is_some()
}

fn resolve_spec(spec: &str, cwd: &Path, branch_full: &str, force_option: bool) -> Option<PushSpec> {
    let mut spec = spec;
    let mut force = force_option;
    if let Some(rest) = spec.strip_prefix('+') {
        force = true;
        spec = rest;
    }
    if spec.is_empty() || spec.contains('*') {
        return None;
    }
    let (src, dst) = spec.split_once(':').unwrap_or((spec, ""));
    if src.is_empty() && dst.is_empty() || dst.contains(':') {
        return None;
    }
    let delete = src.is_empty();
    let source_oid = if delete { String::new() } else { object_id(src, cwd)? };
    let destination = if !dst.is_empty() {
        if !valid_ref(dst) {
            return None;
        }
        dst.to_string()
    } else if src == "HEAD" || src == "@" {
        branch_full.to_string()
    } else {
        normalize_branch_dest(src, cwd)?
    };
    let source = if delete {
        String::new()
    } else {
        normalize_branch_dest(src, cwd).unwrap_or_else(|| src.to_string())
    };
    Some(PushSpec {
        source,
        source_oid,
        destination,
        force,
        delete,
    })
}

fn upstream_parts(cwd: &Path, branch_short: &str) -> Option<(String, String)> {
    Some((
        git_config(cwd, &format!("branch.{branch_short}.remote"))?,
        git_config(cwd, &format!("branch.{branch_short}.merge"))?,
    ))
}

/// Resolve the exact semantic target of one push. Unsupported push modes fail
/// closed; an explicit refspec remains available to the user in those cases.
pub(crate) fn resolve(cmd: &str, cwd: &Path) -> Result<PushPlan> {
    let Some(words) = push_words(cmd) else {
        bail!("not a standalone git push command");
    };
    let mut dir = cwd.to_path_buf();
    let mut i = 1;
    while i < words.len() {
        match words[i].as_str() {
            "push" => break,
            "-C" => {
                let part = words
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("git -C is missing its directory"))?;
                dir = if Path::new(part).is_absolute() {
                    PathBuf::from(part)
                } else {
                    dir.join(part)
                };
                i += 2;
            }
            "--no-pager" | "-P" | "--no-optional-locks" => i += 1,
            _ => bail!("repository-location overrides are not supported for approved pushes"),
        }
    }
    if words.get(i).map(String::as_str) != Some("push") {
        bail!("not a git push command");
    }

    let mut positional = Vec::new();
    let mut options = Vec::new();
    let mut force_option = false;
    let mut set_upstream = false;
    for arg in &words[i + 1..] {
        match arg.as_str() {
            "-f" | "--force" => force_option = true,
            "--force-if-includes" => options.push("--force-if-includes".to_string()),
            "-u" | "--set-upstream" => set_upstream = true,
            "-q" | "--quiet" => options.push("--quiet".to_string()),
            "-v" | "--verbose" => options.push("--verbose".to_string()),
            "--atomic" | "--no-atomic" | "--ipv4" | "--ipv6" | "--progress" | "--no-progress" => {
                options.push(arg.clone())
            }
            _ if arg.starts_with('-') => {
                bail!("push option `{arg}` is not modeled; use an explicit simpler push")
            }
            _ => positional.push(arg.clone()),
        }
    }
    if positional.len() > 2 {
        bail!("a push with more than one refspec operand is not modeled");
    }
    options.sort();
    options.dedup();
    if set_upstream {
        options.push("--set-upstream".to_string());
    }
    options.sort();
    options.dedup();

    let repo_cwd = crate::winpath::canonicalize(&dir)
        .map_err(|e| anyhow::anyhow!("cannot resolve the push repository directory: {e}"))?;
    if crate::git_repo::push_safe(&repo_cwd).is_none() {
        bail!("repository-local git configuration affects push transport or execution and is not pinned safely");
    }
    let gitdir = git_query(&repo_cwd, &["rev-parse", "--absolute-git-dir"])
        .ok_or_else(|| anyhow::anyhow!("the push directory is not a git repository"))?;
    let branch_full = git_query(
        &repo_cwd,
        &["rev-parse", "--symbolic-full-name", "HEAD"],
    );
    let branch_short = branch_full
        .as_deref()
        .and_then(|b| b.strip_prefix("refs/heads/"))
        .map(str::to_string);

    let remote = if let Some(remote) = positional.first() {
        remote.clone()
    } else if let Some(v) = git_config(&repo_cwd, "remote.pushDefault") {
        v
    } else if let Some(branch) = branch_short.as_deref() {
        git_config(&repo_cwd, &format!("branch.{branch}.remote")).unwrap_or_else(|| "origin".into())
    } else {
        "origin".into()
    };
    if remote.contains(['/', '\\', ':']) || remote.starts_with('-') || remote == "." {
        bail!("push remote `{remote}` is not a plain remote name");
    }
    let url = git_query(&repo_cwd, &["remote", "get-url", "--push", &remote])
        .ok_or_else(|| anyhow::anyhow!("push remote `{remote}` has no resolved push URL"))?;
    if !valid_remote_url(&url) {
        bail!("push remote `{remote}` uses a transport nyq does not execute");
    }

    let explicit = positional.get(1).cloned();
    let configured = git_config_all(&repo_cwd, &format!("remote.{remote}.push"));
    let mut specs = Vec::new();
    if let Some(spec) = explicit {
        specs.push(
            resolve_spec(
                &spec,
                &repo_cwd,
                branch_full.as_deref().unwrap_or(""),
                force_option,
            )
            .ok_or_else(|| anyhow::anyhow!("the push refspec cannot be resolved exactly"))?,
        );
    } else if !configured.is_empty() {
        for spec in configured {
            specs.push(
                resolve_spec(
                    &spec,
                    &repo_cwd,
                    branch_full.as_deref().unwrap_or(""),
                    force_option,
                )
                .ok_or_else(|| anyhow::anyhow!("a configured push refspec cannot be resolved exactly"))?,
            );
        }
    } else {
        let Some(branch_full) = branch_full.clone() else {
            bail!("a detached HEAD push needs an explicit refspec");
        };
        let branch_short = branch_short.expect("branch_full under refs/heads");
        let mode = git_config(&repo_cwd, "push.default").unwrap_or_else(|| "simple".into());
        if mode == "matching" {
            bail!("push.default=matching is not modeled; push an explicit refspec");
        }
        if mode == "nothing" {
            bail!("push.default=nothing makes this push a no-op");
        }
        let upstream = upstream_parts(&repo_cwd, &branch_short);
        let destination = match mode.as_str() {
            "simple" => {
                let Some((upstream_remote, merge)) = upstream else {
                    if git_config(&repo_cwd, "push.autoSetupRemote").as_deref() == Some("true") {
                        bail!("push.autoSetupRemote changes repository config; push an explicit refspec first");
                    }
                    bail!("the current branch has no upstream; push an explicit refspec");
                };
                if upstream_remote != remote {
                    bail!("the current branch upstream is not the selected push remote");
                }
                if merge != branch_full {
                    bail!("simple pushes require the upstream branch to have the same name");
                }
                merge
            }
            "current" => branch_full.clone(),
            "upstream" => {
                let Some((upstream_remote, merge)) = upstream else {
                    bail!("the current branch has no upstream; push an explicit refspec");
                };
                if upstream_remote != remote {
                    bail!("the current branch upstream is not the selected push remote");
                }
                merge
            }
            other => bail!("push.default={other} is not modeled"),
        };
        let oid = object_id(&branch_full, &repo_cwd)
            .ok_or_else(|| anyhow::anyhow!("the current branch object cannot be resolved"))?;
        specs.push(PushSpec {
            source: branch_full,
            source_oid: oid,
            destination,
            force: force_option,
            delete: false,
        });
    }
    if specs.is_empty() {
        bail!("the push has no resolved updates");
    }
    Ok(PushPlan {
        repo_cwd,
        gitdir,
        remote,
        url,
        specs,
        options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(dir.path())
            .output()
            .unwrap();
        assert!(init.status.success());
        for (key, value) in [("user.email", "a@example.com"), ("user.name", "a")] {
            let out = std::process::Command::new("git")
                .args(["config", key, value])
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        std::fs::write(dir.path().join("x"), "x\n").unwrap();
        for args in [["add", "x"].as_slice(), ["commit", "-qm", "x"].as_slice()] {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out);
    }

    #[test]
    fn explicit_refspec_resolves_final_url_object_and_destination() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        let oid = object_id("HEAD", dir.path()).unwrap();
        let plan = resolve("git push origin main", dir.path()).unwrap();
        assert_eq!(plan.url, "https://example.invalid/repo.git");
        assert_eq!(plan.specs.len(), 1);
        assert_eq!(plan.specs[0].source, "refs/heads/main");
        assert_eq!(plan.specs[0].source_oid, oid);
        assert_eq!(plan.specs[0].destination, "refs/heads/main");
    }

    #[test]
    fn configured_refspecs_are_part_of_resolution() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        git(
            dir.path(),
            &["config", "--add", "remote.origin.push", "refs/heads/main:refs/heads/other"],
        );
        let plan = resolve("git push origin", dir.path()).unwrap();
        assert_eq!(plan.specs[0].destination, "refs/heads/other");
    }

    #[test]
    fn real_git_dry_run_matches_configured_refspec_resolution() {
        let dir = repo();
        let bare = tempfile::tempdir().unwrap();
        git(bare.path(), &["init", "-q", "--bare", "."]);
        git(
            dir.path(),
            &["remote", "add", "origin", &bare.path().display().to_string()],
        );
        git(
            dir.path(),
            &["config", "--add", "remote.origin.push", "refs/heads/main:refs/heads/other"],
        );
        let out = std::process::Command::new("git")
            .args(["push", "--dry-run", "--porcelain", "origin"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let porcelain = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            porcelain.contains("refs/heads/main:refs/heads/other"),
            "{porcelain}"
        );
        git(
            dir.path(),
            &["remote", "set-url", "origin", "https://example.invalid/repo.git"],
        );
        let plan = resolve("git push origin", dir.path()).unwrap();
        assert_eq!(plan.specs[0].source, "refs/heads/main");
        assert_eq!(plan.specs[0].destination, "refs/heads/other");
    }

    #[test]
    fn multiple_configured_refspecs_and_deletions_are_resolved() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        git(dir.path(), &["config", "--add", "remote.origin.push", "refs/heads/main:refs/heads/a"]);
        git(dir.path(), &["config", "--add", "remote.origin.push", ":refs/heads/old"]);
        let plan = resolve("git push origin", dir.path()).unwrap();
        assert_eq!(plan.specs.len(), 2);
        assert_eq!(plan.specs[0].destination, "refs/heads/a");
        assert!(plan.specs[1].delete);
        assert_eq!(plan.specs[1].destination, "refs/heads/old");
    }

    #[test]
    fn remote_push_default_selects_the_remote() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "backup", "https://example.invalid/repo.git"]);
        git(dir.path(), &["config", "remote.pushDefault", "backup"]);
        git(dir.path(), &["config", "push.default", "current"]);
        let plan = resolve("git push", dir.path()).unwrap();
        assert_eq!(plan.remote, "backup");
        assert_eq!(plan.specs[0].destination, "refs/heads/main");
    }

    #[test]
    fn push_default_current_models_a_branch_without_upstream() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        git(dir.path(), &["config", "push.default", "current"]);
        let plan = resolve("git push origin", dir.path()).unwrap();
        assert_eq!(plan.specs[0].source, "refs/heads/main");
        assert_eq!(plan.specs[0].destination, "refs/heads/main");
    }

    #[test]
    fn simple_without_upstream_fails_closed() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        let err = resolve("git push origin", dir.path()).unwrap_err().to_string();
        assert!(err.contains("no upstream"), "{err}");
    }

    #[test]
    fn rewritten_push_url_is_the_semantic_url() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "ssh://git@example.invalid/raw.git"]);
        git(
            dir.path(),
            &["config", "url.https://rewritten.invalid/repo.git.pushInsteadOf", "ssh://git@example.invalid/raw.git"],
        );
        let plan = resolve("git push origin main", dir.path()).unwrap();
        assert_eq!(plan.url, "https://rewritten.invalid/repo.git");
    }

    #[test]
    fn transport_config_fails_closed() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        git(dir.path(), &["config", "http.sslVerify", "false"]);
        let err = resolve("git push origin main", dir.path()).unwrap_err().to_string();
        assert!(err.contains("transport"), "{err}");
    }

    #[test]
    fn credentials_are_redacted_from_the_displayed_url() {
        let dir = repo();
        git(
            dir.path(),
            &["remote", "add", "origin", "https://token:secret@example.invalid/repo.git"],
        );
        let plan = resolve("git push origin main", dir.path()).unwrap();
        let display = plan.display();
        assert!(display.contains("redacted@example.invalid"), "{display}");
        assert!(!display.contains("secret"), "{display}");
    }

    #[test]
    fn hardened_command_pins_object_url_and_destination() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        let plan = resolve("git push --force origin main", dir.path()).unwrap();
        let command = plan.hardened_shell_command().unwrap();
        assert!(command.contains("credential.helper="), "{command}");
        assert!(command.contains("'https://example.invalid/repo.git'"), "{command}");
        assert!(command.contains(&format!("'+{}:refs/heads/main'", plan.specs[0].source_oid)), "{command}");
    }

    #[test]
    fn compound_or_dynamic_push_is_not_a_push_plan() {
        assert!(!is_push_command("git push origin main && rm x"));
        assert!(!is_push_command("git push origin $BRANCH"));
        assert!(is_push_command("git -C repo push origin main"));
    }
}
