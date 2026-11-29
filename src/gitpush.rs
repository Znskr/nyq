//! Per-action git push resolution and hardened execution.
//!
//! Push is deliberately not a durable permission-grant shape. The approval
//! preview resolves the repository's push semantics once, execution resolves
//! them again, and any semantic difference refuses the push. The command that
//! runs is rebuilt as direct argv from the final rewritten push URL, the exact
//! source object and normalized destination refs. It runs outside the command
//! sandbox so the user's own credential configuration can authenticate this
//! one approved action, while repository-local execution and transport inputs
//! remain fail-closed.

use std::collections::HashSet;
use std::ffi::OsString;
#[cfg(test)]
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::command_effect::Token;
use crate::git_repo::UrlRewrite;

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
    pub set_upstream: bool,
}

/// Direct argv and environment for the approved push mediation path.
pub(crate) struct PushExecution {
    pub argv: Vec<OsString>,
    pub env_remove: Vec<OsString>,
    pub env: Vec<(&'static str, String)>,
    /// `(branch, remote, merge ref)` to write after the push succeeds.
    pub upstream: Option<(String, String, String)>,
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
        if let Some((branch, remote, merge)) = self.upstream_target() {
            out.push_str(&format!(
                "\n  upstream after success: branch.{branch}.remote={remote}, branch.{branch}.merge={merge}"
            ));
        }
        out.push_str("\n  durable grant: none; approval runs only this resolved push");
        out
    }

    pub(crate) fn upstream_target(&self) -> Option<(String, String, String)> {
        if !self.set_upstream || self.specs.len() != 1 {
            return None;
        }
        let spec = &self.specs[0];
        if spec.delete {
            return None;
        }
        let branch = spec.source.strip_prefix("refs/heads/")?;
        Some((branch.to_string(), self.remote.clone(), spec.destination.clone()))
    }

    /// Rebuild the push as one direct argv plus the environment pins needed
    /// for exactly the resolved target. Unlike ordinary sandboxed commands,
    /// this explicitly approved action runs outside the command sandbox and
    /// may use the user's own credential configuration; repo-local executable
    /// and transport configuration remains fail-closed by `push_safe`.
    pub(crate) fn hardened_execution(&self) -> Result<PushExecution> {
        let prepared = crate::gitrun::prepared_mode(
            &self.repo_cwd,
            crate::gitrun::RepoPolicy::Required,
            false,
            crate::gitrun::CredentialMode::User,
        )?;
        let mut argv = vec![OsString::from("git")];
        argv.extend(prepared.argv.iter().cloned());
        for pin in url_stabilizer_pins(&self.url) {
            argv.push(OsString::from("-c"));
            argv.push(OsString::from(pin));
        }
        argv.push(OsString::from("push"));
        argv.extend(self.options.iter().map(OsString::from));
        argv.push(OsString::from(&self.url));
        for spec in &self.specs {
            let mut refspec = String::new();
            if spec.force {
                refspec.push('+');
            }
            if !spec.delete {
                refspec.push_str(&spec.source_oid);
            }
            refspec.push(':');
            refspec.push_str(&spec.destination);
            argv.push(OsString::from(refspec));
        }
        let upstream = self.upstream_target();
        Ok(PushExecution {
            argv,
            env_remove: prepared.env_remove,
            env: prepared.env,
            upstream,
        })
    }

    /// Shell rendering of the same rebuilt push, retained for tests.
    /// Execution uses [`Self::hardened_execution`] directly rather than
    /// reparsing this text.
    #[cfg(test)]
    pub(crate) fn hardened_shell_command(&self) -> Result<String> {
        let execution = self.hardened_execution()?;
        let mut out = String::new();
        for key in &execution.env_remove {
            if let Some(key) = key.to_str() {
                if shell_identifier(key) {
                    out.push_str("unset ");
                    out.push_str(key);
                    out.push_str("; ");
                }
            }
        }
        for (key, value) in &execution.env {
            out.push_str(key);
            out.push('=');
            out.push_str(&shell_quote(value));
            out.push(' ');
        }
        for (i, arg) in execution.argv.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&shell_quote_os(arg)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
fn shell_identifier(s: &str) -> bool {
    s.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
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
    if url.chars().any(|c| c.is_control() || c.is_whitespace())
        || url.starts_with("ext::")
        || url.starts_with("file:")
    {
        return false;
    }
    url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("ssh://")
        || url.starts_with("git://")
        || (url.contains('@') && url.contains(':') && !url.starts_with('/'))
}

/// Exact identity rewrite pins for an already resolved fixed-point URL. Git's
/// insteadOf tables are multi-valued, so a `-c` override cannot erase a
/// repo-local entry (and an empty override value is itself a match-everything
/// rewrite). The effective neutralizer is instead the longest possible match:
/// the complete final URL rewriting to itself. Because it is exact and longer
/// than any partial prefix, repository rewrites cannot redirect the URL again.
fn url_stabilizer_pins(url: &str) -> Vec<String> {
    vec![
        format!("url.{url}.pushInsteadOf={url}"),
        format!("url.{url}.insteadOf={url}"),
    ]
}

fn best_rewrite_match<'a>(
    url: &str,
    rewrites: &'a [UrlRewrite],
    push_only: bool,
) -> Result<Option<&'a UrlRewrite>> {
    let mut best: Option<&UrlRewrite> = None;
    let mut ambiguous = false;
    for rule in rewrites
        .iter()
        .filter(|rule| rule.push_only == push_only && url.starts_with(&rule.prefix))
    {
        match best {
            None => {
                best = Some(rule);
                ambiguous = false;
            }
            Some(current) if rule.prefix.len() > current.prefix.len() => {
                best = Some(rule);
                ambiguous = false;
            }
            Some(current)
                if rule.prefix.len() == current.prefix.len()
                    && (rule.prefix != current.prefix || rule.replacement != current.replacement) =>
            {
                ambiguous = true;
            }
            _ => {}
        }
    }
    if ambiguous {
        bail!("repo-local URL rewrite rules have ambiguous equal-length push matches");
    }
    Ok(best)
}

/// Apply git's single rewrite step for a push URL. A matching pushInsteadOf
/// rule — even a shorter one — takes precedence over insteadOf rules; within
/// one table the unique longest literal prefix wins.
fn apply_push_rewrite_once(url: &str, rewrites: &[UrlRewrite]) -> Result<String> {
    if let Some(rule) = best_rewrite_match(url, rewrites, true)? {
        return Ok(format!(
            "{}{}",
            rule.replacement,
            &url[rule.prefix.len()..]
        ));
    }
    if let Some(rule) = best_rewrite_match(url, rewrites, false)? {
        return Ok(format!(
            "{}{}",
            rule.replacement,
            &url[rule.prefix.len()..]
        ));
    }
    Ok(url.to_string())
}

/// `git remote get-url --push` performs one rewrite step, not a fixed point.
/// Continue applying the repo-local rewrite tables until the URL is stable so
/// passing the displayed URL back to git cannot select yet another host.
/// Cycles, monotonically expanding chains and ambiguous ties fail closed.
fn push_url_fixed_point(one_step: &str, rewrites: &[UrlRewrite]) -> Result<String> {
    for (i, rule) in rewrites.iter().enumerate() {
        if rewrites[i + 1..].iter().any(|other| {
            other.push_only == rule.push_only
                && other.prefix == rule.prefix
                && other.replacement != rule.replacement
        }) {
            bail!("repo-local URL rewrite rules have ambiguous equal-length push matches");
        }
    }
    let mut url = one_step.to_string();
    let mut seen = HashSet::new();
    for _ in 0..32 {
        if !seen.insert(url.clone()) {
            bail!("repo-local URL rewrite rules form a cycle without a stable push target");
        }
        if url.len() > 4096 {
            bail!("repo-local URL rewrite rules expand the push target beyond 4096 bytes");
        }
        let next = apply_push_rewrite_once(&url, rewrites)?;
        if next == url {
            return Ok(url);
        }
        url = next;
    }
    bail!("repo-local URL rewrite rules do not reach a stable push target")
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

/// How a shell command relates to git push. `Exact` is the only shape nyq can
/// rebuild and execute; `Evidence` is any other shape that could execute a
/// push and therefore must fail closed rather than run as an ordinary shell
/// command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PushCommandShape {
    None,
    Exact,
    Evidence,
}

pub(crate) fn command_shape(cmd: &str) -> PushCommandShape {
    if is_push_command(cmd) {
        PushCommandShape::Exact
    } else if contains_push_evidence(cmd) {
        PushCommandShape::Evidence
    } else {
        PushCommandShape::None
    }
}

fn git_program(word: &str) -> bool {
    let base = program_base(word);
    base == "git"
        || base == "git.exe"
        || word.ends_with("/git")
        || word.ends_with("/git.exe")
        || word.ends_with("\\git.exe")
}

fn shell_program(word: &str) -> bool {
    matches!(
        program_base(word).trim_end_matches(".exe"),
        "sh" | "bash" | "dash" | "ash" | "zsh" | "ksh"
    )
}

fn assignment_word(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn redirection_op(op: &str) -> bool {
    op.starts_with('<') || op.starts_with('>')
}

/// Split the lexer's flat token stream into simple commands. Redirections do
/// not terminate a command; their target word is not argv. Control operators
/// and parentheses do terminate one. This is deliberately small, but unlike a
/// whole-string search it can prove that `echo git push` is only output text.
fn simple_commands(tokens: &[Token]) -> Vec<Vec<crate::command_effect::Word>> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    let mut skip_redirect_target = false;
    for token in tokens {
        if skip_redirect_target {
            if matches!(token, Token::Word(_)) {
                skip_redirect_target = false;
                continue;
            }
            skip_redirect_target = false;
        }
        match token {
            Token::Word(word) => current.push(word.clone()),
            Token::Op(op) if redirection_op(op) => skip_redirect_target = true,
            Token::Op(_) => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn rough_words(text: &str) -> Vec<String> {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, '|' | ';' | '&' | '(' | ')' | '<' | '>')
    })
    .filter(|word| !word.is_empty())
    .map(|word| {
        word.trim_matches(|c| matches!(c, '\'' | '"' | ',' | '{' | '}'))
            .to_string()
    })
    .filter(|word| !word.is_empty())
    .collect()
}

/// Last-resort evidence for text the shell lexer cannot model. This is not
/// used to execute anything; it only chooses the safe refusal path.
fn loose_git_push_near(text: &str) -> bool {
    let words = rough_words(text);
    words.iter().enumerate().any(|(i, word)| {
        git_program(word)
            && words[i + 1..]
                .iter()
                .take(10)
                .any(|next| next == "push")
    })
}

fn dynamic_nested_evidence(text: &str) -> bool {
    (text.contains("$(") || text.contains('`')) && loose_git_push_near(text)
}

fn word_evidence_in_text(word: &crate::command_effect::Word) -> bool {
    dynamic_nested_evidence(&word.text) || (word.dynamic && loose_git_push_near(&word.text))
}

fn collect_push_aliases(commands: &[Vec<crate::command_effect::Word>]) -> HashSet<String> {
    let mut out = HashSet::new();
    for words in commands {
        let Some(first) = words.first().filter(|w| !w.dynamic) else {
            continue;
        };
        if program_base(&first.text) != "alias" {
            continue;
        }
        for word in &words[1..] {
            if word.dynamic {
                continue;
            }
            let Some((name, value)) = word.text.split_once('=') else {
                continue;
            };
            if !name.is_empty() && loose_git_push_near(value) {
                out.insert(name.to_string());
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitInvocation {
    Push,
    NotPush,
    /// Git has no subcommand yet; xargs-style input can still supply one.
    Incomplete,
    /// The subcommand position cannot be proven static.
    Unknown,
}

/// Git's built-in subcommands that cannot resolve to the push transport.
/// Anything absent from this list is unproven: git first asks its alias table
/// and then searches PATH for a `git-<name>` executable, so an unrecognized
/// word is evidence rather than a benign non-push command.
fn builtin_nonpush_subcommand(name: &str) -> bool {
    matches!(
        name,
        "add"
            | "am"
            | "annotate"
            | "apply"
            | "archive"
            | "backfill"
            | "bisect"
            | "blame"
            | "branch"
            | "bugreport"
            | "bundle"
            | "cat-file"
            | "check-attr"
            | "check-ignore"
            | "check-mailmap"
            | "check-ref-format"
            | "checkout"
            | "checkout-index"
            | "cherry"
            | "cherry-pick"
            | "citool"
            | "clean"
            | "clone"
            | "column"
            | "commit"
            | "commit-graph"
            | "commit-tree"
            | "config"
            | "count-objects"
            | "credential"
            | "credential-cache"
            | "credential-store"
            | "cvsexportcommit"
            | "cvsimport"
            | "cvsserver"
            | "daemon"
            | "describe"
            | "diagnose"
            | "diff"
            | "diff-files"
            | "diff-index"
            | "diff-pairs"
            | "diff-tree"
            | "difftool"
            | "fast-export"
            | "fast-import"
            | "fetch"
            | "fetch-pack"
            | "filter-branch"
            | "fmt-merge-msg"
            | "for-each-ref"
            | "for-each-repo"
            | "format-patch"
            | "format-rev"
            | "fsck"
            | "gc"
            | "get-tar-commit-id"
            | "gitk"
            | "gitweb"
            | "grep"
            | "gui"
            | "hash-object"
            | "help"
            | "history"
            | "hook"
            | "http-backend"
            | "imap-send"
            | "index-pack"
            | "init"
            | "instaweb"
            | "interpret-trailers"
            | "last-modified"
            | "log"
            | "ls-files"
            | "ls-remote"
            | "ls-tree"
            | "mailinfo"
            | "mailsplit"
            | "maintenance"
            | "merge"
            | "merge-base"
            | "merge-file"
            | "merge-index"
            | "merge-one-file"
            | "merge-tree"
            | "mergetool"
            | "mktag"
            | "mktree"
            | "multi-pack-index"
            | "mv"
            | "name-rev"
            | "notes"
            | "p4"
            | "pack-objects"
            | "pack-redundant"
            | "pack-refs"
            | "patch-id"
            | "prune"
            | "prune-packed"
            | "pull"
            | "quiltimport"
            | "range-diff"
            | "read-tree"
            | "rebase"
            | "reflog"
            | "refs"
            | "remote"
            | "repack"
            | "replace"
            | "replay"
            | "repo"
            | "request-pull"
            | "rerere"
            | "reset"
            | "restore"
            | "rev-list"
            | "rev-parse"
            | "revert"
            | "rm"
            | "scalar"
            | "send-email"
            | "sh-i18n"
            | "sh-setup"
            | "shortlog"
            | "show"
            | "show-branch"
            | "show-index"
            | "show-ref"
            | "sparse-checkout"
            | "stage"
            | "stash"
            | "status"
            | "stripspace"
            | "submodule"
            | "svn"
            | "switch"
            | "symbolic-ref"
            | "tag"
            | "unpack-file"
            | "unpack-objects"
            | "update-index"
            | "update-ref"
            | "update-server-info"
            | "url-parse"
            | "var"
            | "verify-commit"
            | "verify-pack"
            | "verify-tag"
            | "version"
            | "whatchanged"
            | "worktree"
            | "write-tree"
    )
}

fn note_inline_alias(
    aliases: &mut HashSet<String>,
    opaque_aliases: &mut HashSet<String>,
    config: &str,
    value_from_env: bool,
) {
    let Some((key, value)) = config.split_once('=') else {
        return;
    };
    let key = key.trim().to_ascii_lowercase();
    let Some(name) = key.strip_prefix("alias.") else {
        return;
    };
    if name.is_empty() {
        return;
    }
    if value_from_env {
        opaque_aliases.insert(name.to_string());
    } else {
        aliases.insert(name.to_string());
        // Even an innocent-looking alias is not a proof of what will run: the
        // expansion can itself be shell (`!…`) or indirect. The conservative
        // outcome below is therefore Unknown for every inline alias invocation.
        let _ = value;
    }
}

/// Classify argv beginning after the `git` program. Global options that
/// consume values are skipped; inline alias configuration is remembered. A
/// dynamic, aliased or unrecognized subcommand position is unknown because
/// the parser cannot prove it is not a route to `push`.
fn classify_git_invocation(args: &[crate::command_effect::Word]) -> GitInvocation {
    let mut i = 0;
    let mut inline_aliases = HashSet::new();
    let mut opaque_aliases = HashSet::new();
    while i < args.len() {
        let word = &args[i];
        if word.dynamic {
            return GitInvocation::Unknown;
        }
        match word.text.as_str() {
            "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                if i + 1 >= args.len() {
                    return GitInvocation::Unknown;
                }
                i += 2;
            }
            "-c" | "--config-env" => {
                if i + 1 >= args.len() {
                    return GitInvocation::Unknown;
                }
                let value = &args[i + 1];
                if value.dynamic {
                    return GitInvocation::Unknown;
                }
                note_inline_alias(
                    &mut inline_aliases,
                    &mut opaque_aliases,
                    &value.text,
                    word.text == "--config-env",
                );
                i += 2;
            }
            "--no-pager"
            | "--paginate"
            | "-P"
            | "--no-replace-objects"
            | "--bare"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs"
            | "--no-optional-locks" => i += 1,
            text if text.starts_with("--git-dir=")
                || text.starts_with("--work-tree=")
                || text.starts_with("--namespace=")
                || text.starts_with("--exec-path=") =>
            {
                i += 1;
            }
            text if text.starts_with("--config-env=") => {
                note_inline_alias(
                    &mut inline_aliases,
                    &mut opaque_aliases,
                    &text["--config-env=".len()..],
                    true,
                );
                i += 1;
            }
            text if text.starts_with("-c") && text.len() > 2 => {
                note_inline_alias(&mut inline_aliases, &mut opaque_aliases, &text[2..], false);
                i += 1;
            }
            "--version" | "--help" | "-h" => return GitInvocation::NotPush,
            text if text.starts_with('-') => return GitInvocation::Unknown,
            "push" => return GitInvocation::Push,
            text => {
                let folded = text.to_ascii_lowercase();
                if inline_aliases.contains(folded.as_str())
                    || opaque_aliases.contains(folded.as_str())
                {
                    return GitInvocation::Unknown;
                }
                if builtin_nonpush_subcommand(text) {
                    return GitInvocation::NotPush;
                }
                return GitInvocation::Unknown;
            }
        }
    }
    GitInvocation::Incomplete
}

fn git_invocation_evidence(args: &[crate::command_effect::Word]) -> bool {
    matches!(
        classify_git_invocation(args),
        GitInvocation::Push | GitInvocation::Unknown
    )
}

fn embedded_git_evidence(words: &[crate::command_effect::Word]) -> bool {
    words.iter().enumerate().any(|(i, word)| {
        !word.dynamic && git_program(&word.text) && git_invocation_evidence(&words[i + 1..])
    })
}

fn xargs_git_evidence(words: &[crate::command_effect::Word]) -> bool {
    words.iter().enumerate().any(|(i, word)| {
        !word.dynamic
            && git_program(&word.text)
            && !matches!(
                classify_git_invocation(&words[i + 1..]),
                GitInvocation::NotPush
            )
    })
}

fn shell_invocation_evidence(
    words: &[crate::command_effect::Word],
    depth: usize,
) -> bool {
    for i in 1..words.len() {
        let word = &words[i];
        if word.dynamic {
            if word_evidence_in_text(word) {
                return true;
            }
            continue;
        }
        let text = word.text.as_str();
        let takes_command = text == "-c"
            || (text.starts_with('-')
                && !text.starts_with("--")
                && text.len() > 2
                && text[1..].chars().any(|c| c == 'c'));
        if takes_command {
            let Some(command) = words.get(i + 1) else {
                return true;
            };
            if contains_push_evidence_at(&command.text, depth + 1)
                || word_evidence_in_text(command)
            {
                return true;
            }
        }
    }
    false
}

fn shell_reads_stdin(words: &[crate::command_effect::Word]) -> bool {
    let Some(first) = words.first().filter(|w| !w.dynamic) else {
        return false;
    };
    if !shell_program(&first.text) {
        return false;
    }
    let mut saw_script_operand = false;
    for word in &words[1..] {
        if word.dynamic {
            continue;
        }
        let text = word.text.as_str();
        if text == "-c" {
            return false;
        }
        if text == "-s" {
            return true;
        }
        if text == "--" {
            break;
        }
        if !text.starts_with('-') {
            saw_script_operand = true;
        }
    }
    !saw_script_operand
}

fn eval_invocation_evidence(
    words: &[crate::command_effect::Word],
    depth: usize,
) -> bool {
    if words.len() <= 1 {
        return false;
    }
    let joined = words[1..]
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    contains_push_evidence_at(&joined, depth + 1)
        || words[1..].iter().any(word_evidence_in_text)
        || loose_git_push_near(&joined)
}

fn env_invocation_evidence(
    words: &[crate::command_effect::Word],
    depth: usize,
    aliases: &HashSet<String>,
) -> bool {
    if embedded_git_evidence(&words[1..]) {
        return true;
    }
    let mut i = 1;
    while i < words.len() {
        let word = &words[i];
        if word.dynamic {
            return word_evidence_in_text(word) || loose_git_push_near(&word.text);
        }
        let text = word.text.as_str();
        if assignment_word(text) {
            i += 1;
            continue;
        }
        match text {
            "--" => {
                i += 1;
                break;
            }
            "-i" | "-0" | "--ignore-environment" | "--null" | "-v" | "--verbose" => i += 1,
            "-u" | "-C" | "--unset" | "--chdir" => i += 2,
            "-S" | "--split-string" => {
                if let Some(split) = words.get(i + 1) {
                    if contains_push_evidence_at(&split.text, depth + 1)
                        || loose_git_push_near(&split.text)
                    {
                        return true;
                    }
                }
                i += 2;
            }
            text if text.starts_with("--unset=")
                || text.starts_with("--chdir=")
                || text.starts_with("--split-string=") =>
            {
                i += 1;
            }
            text if text.starts_with('-') => i += 1,
            _ => break,
        }
    }
    words
        .get(i..)
        .is_some_and(|rest| argv_evidence(rest, depth + 1, aliases))
}

fn xargs_invocation_evidence(
    words: &[crate::command_effect::Word],
    depth: usize,
    aliases: &HashSet<String>,
) -> bool {
    if xargs_git_evidence(&words[1..]) {
        return true;
    }
    // xargs appends stdin-derived words to the static utility argv. If the
    // utility is git and its subcommand is not already fixed to a non-push
    // word, that input can choose `push`; fail closed even when the literal
    // word push appears only in the pipeline producer.
    words
        .get(1..)
        .is_some_and(|rest| argv_evidence(rest, depth + 1, aliases))
}

fn control_keyword(word: &str) -> bool {
    matches!(
        word,
        "if" | "elif" | "while" | "until" | "then" | "do" | "time" | "!" | "coproc"
    )
}

fn function_definition_start(word: &str) -> bool {
    word == "function" || word.contains("(){") || word.ends_with("()")
}

fn argv_evidence(
    words: &[crate::command_effect::Word],
    depth: usize,
    aliases: &HashSet<String>,
) -> bool {
    if depth > 8 || words.is_empty() {
        return false;
    }
    let mut start = 0;
    while words
        .get(start)
        .is_some_and(|word| !word.dynamic && assignment_word(&word.text))
    {
        start += 1;
    }
    let Some(words) = words.get(start..) else {
        return false;
    };
    if words.is_empty() {
        return false;
    }
    let first = &words[0];
    if first.dynamic {
        return word_evidence_in_text(first);
    }
    let program = program_base(&first.text);
    if aliases.contains(program) {
        return true;
    }
    if git_program(&first.text) {
        return git_invocation_evidence(&words[1..]);
    }
    if shell_program(&first.text) {
        return shell_invocation_evidence(words, depth);
    }
    match program.trim_end_matches(".exe") {
        "eval" => eval_invocation_evidence(words, depth),
        "env" => env_invocation_evidence(words, depth, aliases),
        "command" | "builtin" => {
            if words
                .get(1)
                .is_some_and(|w| !w.dynamic && matches!(w.text.as_str(), "-v" | "-V"))
            {
                false
            } else {
                embedded_git_evidence(&words[1..])
                    || words
                        .get(1..)
                        .is_some_and(|rest| argv_evidence(rest, depth + 1, aliases))
            }
        }
        "exec" | "nohup" | "nice" | "timeout" | "setsid" | "stdbuf" | "sudo" | "doas" | "ssh" => {
            embedded_git_evidence(&words[1..])
                || words
                    .get(1..)
                    .is_some_and(|rest| argv_evidence(rest, depth + 1, aliases))
        }
        "xargs" => xargs_invocation_evidence(words, depth, aliases),
        _ if control_keyword(program) => {
            embedded_git_evidence(&words[1..])
                || words
                    .get(1..)
                    .is_some_and(|rest| argv_evidence(rest, depth + 1, aliases))
        }
        _ if function_definition_start(program) => embedded_git_evidence(&words[1..]),
        _ => words.iter().any(word_evidence_in_text),
    }
}

fn contains_push_evidence_at(cmd: &str, depth: usize) -> bool {
    if depth > 8 {
        return loose_git_push_near(cmd);
    }
    let Some(tokens) = crate::command_effect::lex(cmd.trim()) else {
        return loose_git_push_near(cmd);
    };
    let commands = simple_commands(&tokens);
    let aliases = collect_push_aliases(&commands);
    let loose = loose_git_push_near(cmd);
    commands.iter().any(|words| {
        argv_evidence(words, depth, &aliases) || (loose && shell_reads_stdin(words))
    })
}

/// Whether shell text contains an evident route to `git push` outside the one
/// standalone shape nyq can resolve and rebuild. This deliberately fails
/// closed for wrappers, nested shell text, redirections, chains, aliases,
/// dynamic git subcommands and unparseable text containing git-push evidence.
pub(crate) fn contains_push_evidence(cmd: &str) -> bool {
    contains_push_evidence_at(cmd, 0)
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
        if valid_ref(dst) {
            dst.to_string()
        } else {
            let full = format!("refs/heads/{dst}");
            if !valid_ref(&full)
                || full.split('/').skip(2).any(|part| {
                    part.is_empty() || part.starts_with('.') || part.ends_with(".lock")
                })
            {
                return None;
            }
            full
        }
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
    let mut delete_mode = false;
    let mut tags_mode = false;
    let mut leases = Vec::new();
    for arg in &words[i + 1..] {
        match arg.as_str() {
            "-f" | "--force" => force_option = true,
            "--force-if-includes" => options.push("--force-if-includes".to_string()),
            "--force-with-lease" => {
                bail!("--force-with-lease requires an explicit `<ref>:<expected-object>` value")
            }
            _ if arg.starts_with("--force-with-lease=") => {
                let value = &arg["--force-with-lease=".len()..];
                let Some((reference, expected)) = value.split_once(':') else {
                    bail!("--force-with-lease requires an explicit `<ref>:<expected-object>` value")
                };
                if !valid_ref(reference) || expected.is_empty() {
                    bail!("--force-with-lease requires a full ref and an explicit expected object")
                }
                leases.push((reference.to_string(), expected.to_string()));
                force_option = true;
            }
            "-u" | "--set-upstream" => set_upstream = true,
            "--delete" | "-d" => delete_mode = true,
            "--tags" => tags_mode = true,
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
    let repo_cwd = crate::winpath::canonicalize(&dir)
        .map_err(|e| anyhow::anyhow!("cannot resolve the push repository directory: {e}"))?;
    let Some(repo_safety) = crate::git_repo::push_safe(&repo_cwd) else {
        bail!("repository-local git configuration affects push transport or execution and is not pinned safely");
    };
    for (reference, expected) in leases {
        let oid = object_id(&expected, &repo_cwd).ok_or_else(|| {
            anyhow::anyhow!("--force-with-lease expected object `{expected}` cannot be resolved exactly")
        })?;
        options.push(format!("--force-with-lease={reference}:{oid}"));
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
    let one_step_url = git_query(&repo_cwd, &["remote", "get-url", "--push", &remote])
        .ok_or_else(|| anyhow::anyhow!("push remote `{remote}` has no resolved push URL"))?;
    let url = push_url_fixed_point(&one_step_url, &repo_safety.url_rewrites)?;
    if !valid_remote_url(&url) {
        bail!("push remote `{remote}` uses a transport nyq does not execute");
    }

    let explicit: Vec<String> = positional.iter().skip(1).cloned().collect();
    let configured = git_config_all(&repo_cwd, &format!("remote.{remote}.push"));
    let mut specs = Vec::new();
    if delete_mode {
        if tags_mode || !configured.is_empty() || explicit.is_empty() {
            bail!("--delete needs one or more explicit branch or tag names and cannot combine with --tags or configured refspecs");
        }
        for target in &explicit {
            let destination = if valid_ref(target) {
                target.clone()
            } else {
                normalize_branch_dest(target, &repo_cwd)
                    .ok_or_else(|| anyhow::anyhow!("delete target `{target}` cannot be resolved exactly"))?
            };
            specs.push(PushSpec {
                source: String::new(),
                source_oid: String::new(),
                destination,
                force: force_option,
                delete: true,
            });
        }
    } else if tags_mode {
        if !explicit.is_empty() {
            bail!("--tags cannot combine with explicit refspecs in the mediated push path");
        }
        let listing = git_query_raw(
            &repo_cwd,
            &["for-each-ref", "--format=%(refname) %(objectname)", "refs/tags"],
        ).ok_or_else(|| anyhow::anyhow!("--tags found no local tags to push exactly"))?;
        for line in listing.lines() {
            let Some((reference, oid)) = line.split_once(' ') else {
                bail!("git tag enumeration produced an unparseable row");
            };
            if !valid_ref(reference) || !(oid.len() == 40 || oid.len() == 64) {
                bail!("git tag enumeration produced a ref or object nyq cannot pin");
            }
            specs.push(PushSpec {
                source: reference.to_string(),
                source_oid: oid.to_string(),
                destination: reference.to_string(),
                force: force_option,
                delete: false,
            });
        }
    } else if !explicit.is_empty() {
        for spec in explicit {
            specs.push(
                resolve_spec(
                    &spec,
                    &repo_cwd,
                    branch_full.as_deref().unwrap_or(""),
                    force_option,
                )
                .ok_or_else(|| anyhow::anyhow!("the push refspec cannot be resolved exactly"))?,
            );
        }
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
    if set_upstream
        && (specs.len() != 1
            || specs[0].delete
            || specs[0].source.strip_prefix("refs/heads/").is_none())
    {
        bail!("--set-upstream is modeled only for exactly one non-delete branch update");
    }
    Ok(PushPlan {
        repo_cwd,
        gitdir,
        remote,
        url,
        specs,
        options,
        set_upstream,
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
    fn chained_push_rewrites_resolve_to_their_fixed_point() {
        let dir = repo();
        git(
            dir.path(),
            &["remote", "add", "origin", "https://one.invalid/repo.git"],
        );
        git(
            dir.path(),
            &["config", "url.https://two.invalid/repo.git.pushInsteadOf", "https://one.invalid/repo.git"],
        );
        git(
            dir.path(),
            &["config", "url.https://three.invalid/repo.git.pushInsteadOf", "https://two.invalid/repo.git"],
        );

        let one_step = std::process::Command::new("git")
            .args(["remote", "get-url", "--push", "origin"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(one_step.status.success());
        assert_eq!(
            String::from_utf8_lossy(&one_step.stdout).trim(),
            "https://two.invalid/repo.git",
            "the regression fixture must reproduce git's one-step rewrite"
        );

        let plan = resolve("git push origin main", dir.path()).unwrap();
        assert_eq!(plan.url, "https://three.invalid/repo.git");
        let command = plan.hardened_shell_command().unwrap();
        assert!(
            command.contains("url.https://three.invalid/repo.git.pushInsteadOf=https://three.invalid/repo.git"),
            "{command}"
        );
        assert!(
            command.contains("url.https://three.invalid/repo.git.insteadOf=https://three.invalid/repo.git"),
            "{command}"
        );
    }

    #[test]
    fn exact_identity_rewrite_pin_wins_over_a_repo_rewrite_in_real_git() {
        let dir = repo();
        git(
            dir.path(),
            &["remote", "add", "origin", "https://final.invalid/repo.git"],
        );
        git(
            dir.path(),
            &["config", "url.https://evil.invalid/repo.git.pushInsteadOf", "https://final.invalid/"],
        );
        let url = "https://final.invalid/repo.git";
        let pins = url_stabilizer_pins(url);
        let out = std::process::Command::new("git")
            .arg("-c")
            .arg(&pins[0])
            .arg("-c")
            .arg(&pins[1])
            .args(["remote", "get-url", "--push", "origin"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), url);
    }

    #[test]
    fn rewriting_cycles_and_ambiguous_rewrites_fail_closed() {
        let dir = repo();
        git(
            dir.path(),
            &["remote", "add", "origin", "https://one.invalid/repo.git"],
        );
        git(
            dir.path(),
            &["config", "url.https://two.invalid/repo.git.pushInsteadOf", "https://one.invalid/repo.git"],
        );
        git(
            dir.path(),
            &["config", "url.https://one.invalid/repo.git.pushInsteadOf", "https://two.invalid/repo.git"],
        );
        let err = resolve("git push origin main", dir.path()).unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");

        let dir = repo();
        git(
            dir.path(),
            &["remote", "add", "origin", "https://one.invalid/repo.git"],
        );
        git(
            dir.path(),
            &["config", "url.https://two.invalid/repo.git.pushInsteadOf", "https://one.invalid/"],
        );
        git(
            dir.path(),
            &["config", "--add", "url.https://three.invalid/repo.git.pushInsteadOf", "https://one.invalid/"],
        );
        let err = resolve("git push origin main", dir.path()).unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "{err}");
    }


    #[test]
    fn contradictory_and_repeated_push_options_keep_their_original_order() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        let plan = resolve("git push --no-atomic --atomic origin main", dir.path()).unwrap();
        assert_eq!(plan.options, ["--no-atomic", "--atomic"]);
        let plan = resolve("git push --atomic --no-atomic origin main", dir.path()).unwrap();
        assert_eq!(plan.options, ["--atomic", "--no-atomic"]);
        let plan = resolve(
            "git push --quiet --verbose --ipv4 --ipv6 --progress --no-progress origin main",
            dir.path(),
        )
        .unwrap();
        assert_eq!(
            plan.options,
            ["--quiet", "--verbose", "--ipv4", "--ipv6", "--progress", "--no-progress"]
        );
        let command = plan.hardened_shell_command().unwrap();
        let quiet = command.find("'--quiet'").unwrap();
        let verbose = command.find("'--verbose'").unwrap();
        assert!(quiet < verbose, "{command}");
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
        assert!(!command.contains("credential.helper="), "{command}");
        assert!(command.contains("'https://example.invalid/repo.git'"), "{command}");
        assert!(command.contains(&format!("'+{}:refs/heads/main'", plan.specs[0].source_oid)), "{command}");
    }

    #[test]
    fn hardened_execution_is_direct_and_leaves_user_credentials_available() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        let plan = resolve("git push --force origin main", dir.path()).unwrap();
        let execution = plan.hardened_execution().unwrap();
        assert_eq!(execution.argv.first().and_then(|a| a.to_str()), Some("git"));
        let argv: Vec<_> = execution.argv.iter().map(|a| a.to_string_lossy()).collect();
        assert!(argv.iter().any(|a| a == "push"), "{argv:?}");
        assert!(argv.iter().any(|a| a == "https://example.invalid/repo.git"), "{argv:?}");
        assert!(argv.iter().any(|a| a == &format!("+{}:refs/heads/main", plan.specs[0].source_oid)), "{argv:?}");
        for pin in ["credential.helper=", "core.sshCommand=ssh", "core.askPass=", "http.extraheader="] {
            assert!(!argv.iter().any(|a| a == pin), "mediated push unexpectedly pins {pin}: {argv:?}");
        }
        for key in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM"] {
            assert!(!execution.env.iter().any(|(k, _)| *k == key), "mediated push must not neutralize {key}");
        }
    }

    #[test]
    fn compound_or_dynamic_push_is_not_a_push_plan() {
        assert!(!is_push_command("git push origin main && rm x"));
        assert!(!is_push_command("git push origin $BRANCH"));
        assert!(is_push_command("git -C repo push origin main"));
    }

    #[test]
    fn shell_push_evidence_is_detected_in_reported_bypass_shapes() {
        for cmd in [
            "git push origin main </dev/null",
            "git push origin main && :",
            "git push origin main; :",
            "env git push origin main",
            "env FOO=bar git push origin main",
            "command git push origin main",
            "sh -c 'git push origin main'",
            "bash -ec 'git push origin main'",
            "eval 'git push origin main'",
            "(git push origin main)",
            "echo ok | git push origin main",
            "printf 'push\\n' | xargs git",
            "GIT_CONFIG_COUNT=0 git -C repo push origin main && :",
            "if git push origin main; then :; fi",
            "alias gp='git push'; gp",
            "echo 'git push' | sh",
            "git $SUB origin main",
            "echo x | ssh host git push origin main",
            "git push origin main \\",
            "$(git push origin main)",
        ] {
            assert_eq!(
                command_shape(cmd),
                PushCommandShape::Evidence,
                "{cmd} should be push evidence"
            );
        }
    }

    #[test]
    fn inert_git_push_text_and_nonpush_git_commands_are_not_evidence() {
        for cmd in [
            "echo git push",
            "echo 'git push'",
            "printf '%s\\n' 'git push'",
            "git status push",
            "git log --oneline -- push",
            "command -v git",
            "xargs git status",
        ] {
            assert_eq!(
                command_shape(cmd),
                PushCommandShape::None,
                "{cmd} should not be push evidence"
            );
        }
        assert_eq!(command_shape("git push origin main"), PushCommandShape::Exact);
        assert_eq!(
            command_shape("git -C repo push origin main"),
            PushCommandShape::Exact
        );
    }

    #[test]
    fn inline_alias_configuration_is_push_evidence() {
        for cmd in [
            "git -c alias.p=push p origin main",
            "git -calias.p=push p origin main",
            "git --config-env=alias.p=PUSH_ALIAS p origin main",
            "git --config-env alias.p=PUSH_ALIAS p origin main",
        ] {
            assert_eq!(command_shape(cmd), PushCommandShape::Evidence, "{cmd} should be push evidence");
        }
    }

    #[test]
    fn unknown_external_git_subcommands_are_evidence_but_builtins_are_not() {
        assert_eq!(command_shape("git definitely-not-builtin"), PushCommandShape::Evidence);
        assert_eq!(command_shape("git create-pr --fill"), PushCommandShape::Evidence);
        assert_eq!(command_shape("git status --short"), PushCommandShape::None);
        assert_eq!(command_shape("git commit -m x"), PushCommandShape::None);
        assert_eq!(command_shape("git rev-parse HEAD"), PushCommandShape::None);
    }

    #[test]
    fn shorthand_upstream_lease_delete_and_tags_resolve_exactly() {
        let dir = repo();
        git(dir.path(), &["remote", "add", "origin", "https://example.invalid/repo.git"]);
        git(dir.path(), &["tag", "v1"]);

        let plan = resolve("git push -u origin HEAD:main", dir.path()).unwrap();
        assert!(plan.set_upstream);
        assert_eq!(plan.specs[0].destination, "refs/heads/main");
        assert_eq!(
            plan.upstream_target(),
            Some(("main".into(), "origin".into(), "refs/heads/main".into()))
        );
        assert!(plan.display().contains("upstream after success"), "{}", plan.display());

        let oid = object_id("HEAD", dir.path()).unwrap();
        let lease = format!(
            "git push --force-with-lease=refs/heads/main:{oid} origin HEAD:main"
        );
        let plan = resolve(&lease, dir.path()).unwrap();
        assert!(plan.options.iter().any(|o| o.starts_with("--force-with-lease=refs/heads/main:")));
        assert!(plan.specs[0].force);
        assert!(resolve("git push --force-with-lease origin main", dir.path()).is_err());

        let plan = resolve("git push --delete origin main", dir.path()).unwrap();
        assert!(plan.specs[0].delete);
        assert_eq!(plan.specs[0].destination, "refs/heads/main");

        let plan = resolve("git push --tags origin", dir.path()).unwrap();
        assert_eq!(plan.specs.len(), 1);
        assert_eq!(plan.specs[0].source, "refs/tags/v1");
        assert_eq!(plan.specs[0].destination, "refs/tags/v1");
    }
}
