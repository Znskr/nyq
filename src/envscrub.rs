//! Environment passed to sandboxed commands, and under `--profile ci` to every
//! shell and tool process.
//!
//! A pull request can put instructions in the checkout. Those instructions
//! must not be able to read CI credentials out of the ambient environment.
//! Ordinary names (`PATH`, `GITHUB_SHA`) stay. Secret-bearing names are
//! removed unless the user listed them in `ci_env_passthrough`. Outside CI a
//! sandboxed command loses them too, unless listed in
//! `sandbox_env_passthrough`: the sandbox hides credential files, and the same
//! credentials must not reach the command through a variable.

use std::ffi::{OsStr, OsString};

/// Names the secret-segment scrubber does not catch on its own, but that
/// CI runtimes and this process use as credentials.
const EXPLICIT: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NYQ_CODEX_AUTH",
    "NPM_TOKEN",
    "NODE_AUTH_TOKEN",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "ZALTHAR_API_KEY",
    "OPENCODE_API_KEY",
    "XAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "DEEPSEEK_API_KEY",
    "NYQ_API_KEY",
    "OPENAI_API_KEY",
];

/// `--profile ci` is the run that checks out untrusted pull-request content
/// next to CI credentials. Scrubbing is tied to that profile name so a
/// repository settings file cannot turn it off.
pub(crate) fn enabled() -> bool {
    crate::profiles::is_ci()
}

/// User-configured names that survive the scrub. A project settings file
/// cannot set this list.
pub(crate) fn passthrough() -> Vec<String> {
    crate::settings::current().ci_env_passthrough
}

/// The names that survive the scrub of a sandboxed command.
pub(crate) fn sandbox_passthrough() -> Vec<String> {
    if enabled() {
        return passthrough();
    }
    crate::settings::current().sandbox_env_passthrough
}

fn names_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// True when `name` must not be inherited by a CI shell or tool process.
pub(crate) fn denied(name: &str) -> bool {
    if crate::tools::redact::env_name_is_secret(name) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("GIT_CONFIG")
        || upper.starts_with("GIT_CONFIG_KEY_")
        || upper.starts_with("GIT_CONFIG_VALUE_")
        || upper.starts_with("GIT_CREDENTIAL_")
        || matches!(
            upper.as_str(),
            "GIT_ASKPASS"
                | "SSH_ASKPASS"
                | "GIT_SSH"
                | "GIT_SSH_COMMAND"
                | "GIT_PROXY_COMMAND"
                | "GIT_CREDENTIAL_HELPER"
        )
    {
        return true;
    }
    EXPLICIT.iter().any(|exact| *exact == upper) || upper.starts_with("ACTIONS_ID_TOKEN_REQUEST_")
}

/// True when `name` must not be inherited by a sandboxed command: what CI
/// drops, SSH agent handles, and names with a word such as in `GITHUB_PAT`
/// or `GOOGLE_APPLICATION_CREDENTIALS`.
pub(crate) fn denied_in_sandbox(name: &str) -> bool {
    denied(name)
        || name.to_ascii_uppercase().split('_').any(|word| {
            matches!(
                word,
                "PAT" | "CREDENTIAL" | "CREDENTIALS" | "PASSPHRASE" | "TOKENS" | "SECRETS"
            )
        })
        || matches!(
            name.to_ascii_uppercase().as_str(),
            "SSH_AUTH_SOCK" | "SSH_AGENT_PID"
        )
}

/// Drop secret-bearing variables. `passthrough` is the only way a denied
/// name is kept. Names that are not valid Unicode are dropped: they cannot
/// be matched against the allow list.
pub(crate) fn scrub(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    passthrough: &[String],
) -> Vec<(OsString, OsString)> {
    scrub_with(vars, passthrough, denied)
}

fn scrub_with(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    passthrough: &[String],
    denied: fn(&str) -> bool,
) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(name, _)| keep(name, passthrough, denied))
        .collect()
}

fn keep(name: &OsStr, passthrough: &[String], denied: fn(&str) -> bool) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if passthrough.iter().any(|allowed| names_equal(allowed, name)) {
        return true;
    }
    !denied(name)
}

/// Replace a process command's environment with the scrubbed parent
/// environment. The Linux sandbox helper is this command's child and starts
/// the shell as its own child, so both inherit the scrubbed set and neither
/// sees the original ambient secrets.
pub(crate) fn apply(cmd: &mut tokio::process::Command, passthrough: &[String]) {
    replace(cmd, passthrough, denied);
}

/// [`apply`] for a sandboxed command.
pub(crate) fn apply_sandbox(cmd: &mut tokio::process::Command, passthrough: &[String]) {
    replace(cmd, passthrough, denied_in_sandbox);
}

fn replace(cmd: &mut tokio::process::Command, passthrough: &[String], denied: fn(&str) -> bool) {
    let connections = crate::provider::custom::env_names(&crate::config::home());
    let vars = without(std::env::vars_os(), &connections, passthrough);
    let kept = scrub_with(vars, passthrough, denied);
    cmd.env_clear();
    cmd.envs(kept);
}

/// Drop the variables saved connections read a key or header from: those can
/// have any name, so the rules for names do not catch them.
fn without(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    used: &[String],
    passthrough: &[String],
) -> Vec<(OsString, OsString)> {
    let listed = |list: &[String], name: &str| list.iter().any(|n| names_equal(n, name));
    vars.into_iter()
        .filter(|(name, _)| {
            name.to_str()
                .is_none_or(|name| listed(passthrough, name) || !listed(used, name))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_a_connection_reads_are_dropped_unless_allowed() {
        let vars = || {
            ["WORK_LOGIN", "PATH"]
                .map(|n| (OsString::from(n), OsString::from("x")))
                .to_vec()
        };
        let used = ["WORK_LOGIN".to_string()];
        let left = |pass: &[String]| without(vars(), &used, pass).len();
        assert_eq!(left(&[]), 1);
        assert_eq!(left(&used), 2);
    }

    fn names(vars: Vec<(&str, &str)>, pass: &[&str]) -> Vec<String> {
        let owned: Vec<(OsString, OsString)> = vars
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        let pass: Vec<String> = pass.iter().map(|s| (*s).to_string()).collect();
        scrub(owned, &pass)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn ci_scrub_drops_tokens_and_keeps_ordinary_names() {
        let kept = names(
            vec![
                ("PATH", "/usr/bin"),
                ("HOME", "/home/ci"),
                ("CI", "true"),
                ("GITHUB_SHA", "abc"),
                ("GITHUB_REF", "refs/pull/1/merge"),
                ("GITHUB_REPOSITORY", "org/repo"),
                ("ACTIONS_STEP_DEBUG", "false"),
                ("GITHUB_TOKEN", "ghs_secret"),
                ("GH_TOKEN", "ghp_secret"),
                ("ACTIONS_RUNTIME_TOKEN", "rt"),
                ("ACTIONS_RUNTIME_URL", "https://runtime.example"),
                ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "oidc"),
                ("ACTIONS_ID_TOKEN_REQUEST_URL", "https://oidc.example"),
                ("OPENAI_API_KEY", "sk-test"),
                ("ANTHROPIC_API_KEY", "sk-ant"),
                ("NYQ_CODEX_AUTH", "/tmp/auth.json"),
                ("AWS_SECRET_ACCESS_KEY", "secret"),
                ("AWS_ACCESS_KEY_ID", "AKIA"),
                ("AWS_SESSION_TOKEN", "sess"),
                ("NPM_TOKEN", "npm"),
                ("NODE_AUTH_TOKEN", "node"),
                ("MY_CUSTOM_SECRET", "x"),
                ("DATABASE_PASSWORD", "pw"),
                ("keyboard", "not-a-secret-name"),
            ],
            &[],
        );
        for stay in [
            "PATH",
            "HOME",
            "CI",
            "GITHUB_SHA",
            "GITHUB_REF",
            "GITHUB_REPOSITORY",
            "ACTIONS_STEP_DEBUG",
            "keyboard",
        ] {
            assert!(kept.iter().any(|n| n == stay), "{stay} dropped: {kept:?}");
        }
        for gone in [
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "ACTIONS_RUNTIME_TOKEN",
            "ACTIONS_RUNTIME_URL",
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
            "ACTIONS_ID_TOKEN_REQUEST_URL",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "NYQ_CODEX_AUTH",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "AWS_SESSION_TOKEN",
            "NPM_TOKEN",
            "NODE_AUTH_TOKEN",
            "MY_CUSTOM_SECRET",
            "DATABASE_PASSWORD",
        ] {
            assert!(!kept.iter().any(|n| n == gone), "{gone} kept: {kept:?}");
        }
    }

    #[test]
    fn sandbox_scrub_drops_forge_and_cloud_credentials() {
        for gone in [
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITLAB_ACCESS_TOKEN",
            "CI_JOB_TOKEN",
            "GITHUB_PAT",
            "BITBUCKET_APP_PASSWORD",
            "AWS_ACCESS_KEY_ID",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GPG_PASSPHRASE",
            "GIT_CONFIG_PARAMETERS",
            "GIT_SSH_COMMAND",
            "SSH_AUTH_SOCK",
        ] {
            assert!(denied_in_sandbox(gone), "{gone} kept");
        }
        for stay in [
            "PATH",
            "PATTERN",
            "CARGO_HOME",
            "GIT_AUTHOR_NAME",
            "TOKENIZERS_PARALLELISM",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(!denied_in_sandbox(stay), "{stay} dropped");
        }
        let vars = ["GITHUB_PAT", "GITHUB_TOKEN"].map(|n| (n.into(), "x".into()));
        let kept = scrub_with(vars, &["GITHUB_PAT".into()], denied_in_sandbox);
        assert_eq!(kept, [("GITHUB_PAT".into(), "x".into())]);
    }

    #[test]
    fn ci_scrub_drops_structured_git_config_and_helper_channels() {
        let kept = names(
            vec![
                ("PATH", "/usr/bin"),
                ("GIT_DIR", "/tmp/repo/.git"),
                (
                    "GIT_CONFIG_PARAMETERS",
                    "'http.extraheader=AUTHORIZATION: basic x'",
                ),
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "http.extraheader"),
                ("GIT_CONFIG_VALUE_0", "AUTHORIZATION: basic x"),
                ("GIT_CONFIG_GLOBAL", "/tmp/config"),
                ("GIT_ASKPASS", "/tmp/askpass"),
                ("SSH_ASKPASS", "/tmp/askpass"),
                ("GIT_SSH", "/tmp/ssh"),
                ("GIT_SSH_COMMAND", "ssh -i /tmp/key"),
                ("GIT_PROXY_COMMAND", "/tmp/proxy"),
                ("GIT_CREDENTIAL_HELPER", "store"),
                ("GIT_CREDENTIAL_TEST", "x"),
            ],
            &[],
        );
        assert!(kept.iter().any(|n| n == "PATH"));
        assert!(
            kept.iter().any(|n| n == "GIT_DIR"),
            "ordinary git plumbing stays: {kept:?}"
        );
        for gone in [
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_CONFIG_VALUE_0",
            "GIT_CONFIG_GLOBAL",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GIT_SSH",
            "GIT_SSH_COMMAND",
            "GIT_PROXY_COMMAND",
            "GIT_CREDENTIAL_HELPER",
            "GIT_CREDENTIAL_TEST",
        ] {
            assert!(!kept.iter().any(|n| n == gone), "{gone} kept: {kept:?}");
        }
    }

    #[test]
    fn passthrough_is_the_only_way_to_keep_a_secret() {
        let kept = names(
            vec![
                ("GITHUB_TOKEN", "ghs"),
                ("OPENAI_API_KEY", "sk"),
                ("PATH", "/bin"),
            ],
            &["GITHUB_TOKEN"],
        );
        assert!(kept.iter().any(|n| n == "GITHUB_TOKEN"));
        assert!(kept.iter().any(|n| n == "PATH"));
        assert!(!kept.iter().any(|n| n == "OPENAI_API_KEY"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_are_dropped() {
        use std::os::unix::ffi::OsStringExt;
        let vars = vec![(OsString::from_vec(vec![0xff, 0xfe]), OsString::from("x"))];
        assert!(scrub(vars, &[]).is_empty());
    }
}
