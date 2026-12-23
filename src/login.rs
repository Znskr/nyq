//! Signing in. nyq Pro (the `zalthar` provider) is the only sign-in nyq
//! offers: `nyq login` / `/login` run its browser sign-in (see
//! [`crate::provider::zalthar`]). Every other provider is configured with
//! its API key environment variable or /setup → Connections, never by a
//! login. This module holds the shared pieces: PKCE secrets, opening the
//! browser, the hidden key prompt, and signing out.
use std::path::Path;

use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

use crate::provider::hosted::{self, Service};

/// Files older versions of nyq wrote for sign-ins that no longer exist
/// (ChatGPT/Codex, the Grok subscription), with a label for each.
const LEFTOVER_FILES: [(&str, &str); 2] =
    [("chatgpt-auth.json", "ChatGPT"), ("grok-auth.json", "Grok")];

/// Whether `name` names nyq Pro (`zalthar`, `nyq-pro`, `nyqpro`).
pub fn is_nyq_pro(name: &str) -> bool {
    Service::parse(name.trim()) == Some(Service::Zalthar)
}

/// The error for asking to sign in to (or out of) anything but nyq Pro.
pub fn only_nyq_pro(name: &str) -> anyhow::Error {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    let detail: String = if crate::account::removed_provider(name) {
        "ChatGPT/Codex and Grok sign-ins were removed; only nyq Pro uses sign-in (`nyq login`)."
            .into()
    } else if let Some(service) = Service::parse(name) {
        match service {
            Service::Anthropic => "set ANTHROPIC_API_KEY (or ANTHROPIC_AUTH_TOKEN); only nyq Pro uses sign-in (`nyq login`).".into(),
            Service::DeepSeek => "set DEEPSEEK_API_KEY; only nyq Pro uses sign-in (`nyq login`).".into(),
            Service::OpencodeGo | Service::Opencode => {
                "set OPENCODE_API_KEY; only nyq Pro uses sign-in (`nyq login`).".into()
            }
            Service::Xai => "set XAI_API_KEY; only nyq Pro uses sign-in (`nyq login`).".into(),
            Service::Zalthar => unreachable!("nyq Pro has a sign-in"),
        }
    } else if lower == "openai" {
        "set NYQ_BASE_URL and NYQ_MODEL (plus NYQ_API_KEY if needed); only nyq Pro uses sign-in (`nyq login`).".into()
    } else if lower == "ollama" {
        "Ollama uses its local endpoint, not a sign-in; select it with `nyq provider ollama`."
            .into()
    } else {
        "configure it in `nyq setup` → Connections (or /setup inside nyq), or sign in to nyq Pro with `nyq login`.".into()
    };
    anyhow::anyhow!("`{name}` has no sign-in: {detail}")
}

/// What to ask for before reading a pasted nyq Pro key.
pub fn key_prompt() -> String {
    format!(
        "Paste your nyq Pro API key from {}",
        crate::provider::zalthar::app_url()
    )
}

pub(crate) fn secret() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

// SHA-256 for PKCE, kept here because the crate has no direct hash dependency.
pub(crate) fn challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Whether sign-in flows must not launch a browser: `NYQ_NO_OPEN_BROWSER`
/// (any non-empty value but `0`) is set, or stdin is not a terminal. Sign-in
/// URLs are printed either way.
pub fn browser_disabled() -> bool {
    use std::io::IsTerminal;
    std::env::var("NYQ_NO_OPEN_BROWSER").is_ok_and(|v| !v.is_empty() && v != "0")
        || !std::io::stdin().is_terminal()
}

/// What to print before a terminal sign-in opens `url`.
pub fn sign_in_prompt(url: &str) -> String {
    if browser_disabled() {
        format!(
            "Open this URL in a browser to sign in:
  {url}"
        )
    } else {
        format!(
            "Opening your browser to sign in. If it doesn't open, visit:
  {url}"
        )
    }
}

/// Open the system browser (unless [`browser_disabled`]); launch failures
/// are intentionally ignored.
pub fn open_browser(url: &str) {
    if browser_disabled() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        // `cmd /c start` splits on `&`, which OAuth URLs contain.
        open_browser_windows(url);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut command;
        #[cfg(target_os = "macos")]
        {
            command = std::process::Command::new("open");
            command.arg(url);
        }
        #[cfg(not(target_os = "macos"))]
        {
            command = std::process::Command::new("xdg-open");
            command.arg(url);
        }
        if let Ok(mut child) = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            let _ = std::thread::Builder::new()
                .name("browser-launch".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

#[cfg(target_os = "windows")]
fn open_browser_windows(url: &str) {
    use std::os::windows::ffi::OsStrExt;
    let file: Vec<u16> = std::ffi::OsStr::new(url)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let op: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(Some(0))
        .collect();
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            params: *const u16,
            dir: *const u16,
            show: i32,
        ) -> isize;
    }
    // SAFETY: both strings are NUL-terminated UTF-16. A result ≤ 32 is a
    // launch failure, which is ignored the same way a missing `open` is.
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        );
    }
}

fn zalthar_env_key_is_set() -> bool {
    std::env::var("ZALTHAR_API_KEY").is_ok_and(|v| !v.trim().is_empty())
}

fn with_zalthar_env_note(mut msg: String, env_key_is_set: bool) -> String {
    if env_key_is_set {
        msg.push('\n');
        msg.push_str("Note: ZALTHAR_API_KEY is still set in your environment; unset it to stop using nyq Pro.");
    }
    msg
}

/// `nyq logout <provider>`: sign out of nyq Pro, the only sign-in.
pub async fn logout(home: &Path, provider: &str) -> Result<String> {
    if !is_nyq_pro(provider) {
        return Err(only_nyq_pro(provider));
    }
    Ok(with_zalthar_env_note(
        zalthar_logout(home).await?,
        zalthar_env_key_is_set(),
    ))
}

/// `nyq logout zalthar`: revoke the CLI key on the server (best effort),
/// then forget it locally.
async fn zalthar_logout(home: &Path) -> Result<String> {
    use crate::provider::zalthar::{revoke_stored, Revoke};
    let revoked = revoke_stored(home).await;
    if !hosted::remove_key(home, Service::Zalthar)? {
        return Ok("No nyq Pro sign-in stored by nyq.".into());
    }
    Ok(match revoked {
        Some(Revoke::Revoked) => "Signed out of nyq Pro and revoked the key.".into(),
        Some(Revoke::NotCliKey) => "Removed the stored nyq Pro key. It was created in the console, so it is still active; revoke it there if you no longer need it.".into(),
        _ => "Removed the stored nyq Pro key. Couldn't reach Zalthar to revoke it; revoke it from Settings → API keys if needed.".into(),
    })
}

/// `nyq logout` without a provider: sign out of nyq Pro and delete what
/// older versions stored for removed sign-ins (ChatGPT, Grok, API keys in
/// `auth.json`). Compatible-provider configurations are left alone.
pub async fn logout_all(home: &Path) -> Result<String> {
    let mut done = Vec::new();
    if crate::provider::zalthar::stored(home).is_some() {
        done.push(zalthar_logout(home).await?);
    }
    for (file, label) in LEFTOVER_FILES {
        match std::fs::remove_file(home.join(file)) {
            Ok(()) => done.push(format!("Removed the old {label} sign-in ({file}).")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {file}")),
        }
    }
    for service in Service::ALL {
        if service != Service::Zalthar && hosted::remove_key(home, service)? {
            done.push(format!(
                "Removed the old {} key from auth.json.",
                service.title()
            ));
        }
    }
    Ok(with_zalthar_env_note(
        if done.is_empty() {
            "No sign-ins stored by nyq.".into()
        } else {
            done.join("\n")
        },
        zalthar_env_key_is_set(),
    ))
}

pub(crate) fn read_secret() -> Result<String> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim().to_owned());
    }
    use crossterm::event::{read, Event, KeyCode, KeyEventKind, KeyModifiers};
    crossterm::terminal::enable_raw_mode()?;
    let result = (|| -> Result<String> {
        let mut key = String::new();
        loop {
            match read()? {
                Event::Paste(text) => key.push_str(&text),
                Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                    KeyCode::Enter => return Ok(key),
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                        anyhow::bail!("cancelled")
                    }
                    KeyCode::Esc => anyhow::bail!("cancelled"),
                    KeyCode::Backspace => {
                        key.pop();
                    }
                    KeyCode::Char(c) => key.push(c),
                    _ => {}
                },
                _ => {}
            }
        }
    })();
    let _ = crossterm::terminal::disable_raw_mode();
    eprintln!();
    Ok(result?.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce() {
        let verifier = secret();
        assert!((43..=128).contains(&verifier.len()));
        assert!(verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)));
        assert_ne!(verifier, secret());
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn only_nyq_pro_has_a_sign_in() {
        for name in ["zalthar", "nyq-pro", "NyqPro", " zalthar "] {
            assert!(is_nyq_pro(name), "{name}");
        }
        for name in ["codex", "chatgpt", "grok", "anthropic", "xai", "custom", ""] {
            assert!(!is_nyq_pro(name), "{name}");
        }
        let error = only_nyq_pro("chatgpt").to_string();
        for part in [
            "`chatgpt`",
            "ChatGPT/Codex and Grok sign-ins were removed",
            "`nyq login`",
        ] {
            assert!(error.contains(part), "{error}");
        }
        let error = only_nyq_pro("anthropic").to_string();
        assert!(
            error.contains("ANTHROPIC_API_KEY") && !error.contains("DEEPSEEK_API_KEY"),
            "{error}"
        );
        let error = only_nyq_pro("work-gateway").to_string();
        assert!(
            error.contains("`nyq setup` → Connections") && error.contains("/setup inside nyq"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn logout_refuses_other_providers() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(home.join("chatgpt-auth.json"), "{}").unwrap();
        for name in ["codex", "grok", "anthropic", "work-gateway"] {
            let error = logout(home, name).await.unwrap_err().to_string();
            assert!(error.contains("has no sign-in"), "{error}");
        }
        assert!(home.join("chatgpt-auth.json").exists());
        assert_eq!(
            logout(home, "nyq-pro").await.unwrap(),
            "No nyq Pro sign-in stored by nyq."
        );
    }

    #[test]
    fn logout_env_key_note_is_concise_and_secret_free() {
        let msg = with_zalthar_env_note("No sign-ins stored by nyq.".into(), true);
        assert_eq!(
            msg,
            "No sign-ins stored by nyq.\nNote: ZALTHAR_API_KEY is still set in your environment; unset it to stop using nyq Pro."
        );
        assert_eq!(
            with_zalthar_env_note("No sign-ins stored by nyq.".into(), false),
            "No sign-ins stored by nyq."
        );
    }

    #[tokio::test]
    async fn logout_all_cleans_up_removed_sign_ins() {
        use crate::provider::custom;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(
            logout_all(home).await.unwrap(),
            "No sign-ins stored by nyq."
        );
        std::fs::write(home.join("chatgpt-auth.json"), "{}").unwrap();
        std::fs::write(home.join("grok-auth.json"), "{}").unwrap();
        hosted::save_key(home, Service::Xai, "xai-key").unwrap();
        hosted::save_key(home, Service::Anthropic, "anthropic-key").unwrap();
        let gateway = custom::Definition {
            id: "work-gateway".into(),
            protocol: custom::Protocol::Anthropic,
            base_url: "https://gateway.example/v1".into(),
            api_key: Some("custom-secret".into()),
            model: "gateway-model".into(),
            ..Default::default()
        };
        custom::save(home, &gateway).unwrap();
        let msg = logout_all(home).await.unwrap();
        for part in [
            "chatgpt-auth.json",
            "grok-auth.json",
            Service::Xai.title(),
            Service::Anthropic.title(),
        ] {
            assert!(msg.contains(part), "{msg}");
        }
        assert!(!msg.contains("secret") && !msg.contains("-key"), "{msg}");
        assert!(!home.join("chatgpt-auth.json").exists());
        assert!(!home.join("grok-auth.json").exists());
        assert!(hosted::read_own(home).unwrap().is_empty());
        // A compatible provider is configuration, not a sign-in: kept.
        assert_eq!(
            custom::get(home, "work-gateway")
                .unwrap()
                .unwrap()
                .api_key
                .as_deref(),
            Some("custom-secret")
        );
        assert_eq!(
            logout_all(home).await.unwrap(),
            "No sign-ins stored by nyq."
        );
    }
}
