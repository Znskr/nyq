//! `install.sh` against a fake download command: nothing leaves the machine.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

/// A folder with a `curl` that serves a release made of a small script.
fn release(dir: &Path) {
    let script = r#"set -e
cd "$1"
mkdir -p files bin pack
printf '#!/bin/sh\necho nyq 9.9.9\n' > pack/nyq
chmod +x pack/nyq
case "$(uname -m)" in arm64|aarch64) arch=aarch64 ;; *) arch=x86_64 ;; esac
case "$(uname -s)" in Darwin) os=apple-darwin ;; *) os=unknown-linux-musl ;; esac
name="nyq-$arch-$os.tar.gz"
tar -czf "files/$name" -C pack nyq
cd files
if command -v sha256sum >/dev/null; then sha256sum "$name"; else shasum -a 256 "$name"; fi > SHA256SUMS
"#;
    let made = Command::new("sh")
        .args(["-c", script, "sh"])
        .arg(dir)
        .status();
    assert!(made.unwrap().success());
    let curl = dir.join("bin/curl");
    let text = format!(
        "#!/bin/sh\necho \"$2\" >> {0}/asked\ncat \"{0}/files/${{2##*/}}\"\n",
        dir.display()
    );
    std::fs::write(&curl, text).unwrap();
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn install(dir: &Path, shell: &str, args: &[&str]) -> Output {
    let path = std::env::var("PATH").unwrap();
    Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
        .args(args)
        .env_clear()
        .env("PATH", format!("{}/bin:{path}", dir.display()))
        .env("HOME", dir.join("home"))
        .env("SHELL", shell)
        .output()
        .unwrap()
}

#[test]
fn a_version_argument_and_the_path_line() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    release(dir);
    let home = dir.join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join(".zshrc"), "alias x=y").unwrap();

    let out = install(dir, "/bin/zsh", &["v0.0.15"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{out:?}");
    assert!(text.contains("Installed nyq 9.9.9"), "{text}");
    let asked = std::fs::read_to_string(dir.join("asked")).unwrap();
    assert!(asked.contains("/download/v0.0.15/"), "{asked}");
    let line = format!("export PATH=\"{}/.local/bin:$PATH\"", home.display());
    let zshrc = || std::fs::read_to_string(home.join(".zshrc")).unwrap();
    assert!(
        zshrc().starts_with("alias x=y\n") && zshrc().contains(&line),
        "{}",
        zshrc()
    );
    assert!(text.contains(".zshrc") && text.contains(&line), "{text}");

    // A second run adds nothing.
    let before = zshrc();
    let out = install(dir, "/bin/zsh", &[]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("already adds"),
        "{out:?}"
    );
    assert_eq!(zshrc(), before);

    install(dir, "/usr/bin/fish", &[]);
    let fish = std::fs::read_to_string(home.join(".config/fish/config.fish")).unwrap();
    assert!(fish.contains("set -gx PATH \""), "{fish}");

    // An unknown shell gets the line to add, and no file changes.
    let out = install(dir, "/bin/tcsh", &[]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("hint: "),
        "{out:?}"
    );

    let out = install(dir, "/bin/zsh", &["1.0;x"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("bad version"),
        "{out:?}"
    );
}
