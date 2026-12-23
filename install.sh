#!/bin/sh
# Installs nyq: curl -fsSL https://nyq.zalthar.com/install.sh | sh
#
# Downloads the release archive for this machine from GitHub, verifies it
# against the release's SHA256SUMS and copies the binary to ~/.local/bin.
#   sh -s -- 0.0.1        install that version instead of the newest
#   NYQ_VERSION=0.0.1     the same
#   NYQ_INSTALL_DIR=DIR   install somewhere other than ~/.local/bin
set -eu

REPO="Znskr/nyq"

err() {
    printf 'install.sh: error: %s\n' "$*" >&2
    exit 1
}

have() {
    command -v "$1" >/dev/null 2>&1
}

case "$(uname -s)" in
    Linux) os_part=unknown-linux-musl ;;
    Darwin) os_part=apple-darwin ;;
    *) err "unsupported operating system '$(uname -s)': this installer ships nyq for Linux and macOS (Windows: see https://github.com/$REPO/releases)" ;;
esac

case "$(uname -m)" in
    x86_64|amd64) arch_part=x86_64 ;;
    aarch64|arm64) arch_part=aarch64 ;;
    *) err "unsupported CPU architecture '$(uname -m)': nyq ships x86_64 and aarch64 binaries" ;;
esac

target="$arch_part-$os_part"
NYQ_VERSION=${1:-${NYQ_VERSION:-}}
case "$NYQ_VERSION" in
    *[!0-9A-Za-z.+-]*) err "bad version '$NYQ_VERSION': expected something like 0.0.1" ;;
esac
archive="nyq-$target.tar.gz"

if [ -n "${NYQ_VERSION:-}" ]; then
    base="https://github.com/$REPO/releases/download/v${NYQ_VERSION#v}"
    wanted="version ${NYQ_VERSION#v}"
else
    base="https://github.com/$REPO/releases/latest/download"
    wanted="the latest release"
fi

if have curl; then
    download() { curl -fsSL "$1"; }
elif have wget; then
    download() { wget -qO- "$1"; }
else
    err "neither curl nor wget is installed: one of them is needed to download nyq"
fi

if have sha256sum; then
    sha256() { sha256sum "$1" | awk '{ print $1 }'; }
elif have shasum; then
    sha256() { shasum -a 256 "$1" | awk '{ print $1 }'; }
else
    err "neither sha256sum nor shasum is installed: one of them is needed to verify the download"
fi

if [ -z "${HOME:-}" ] && [ -z "${NYQ_INSTALL_DIR:-}" ]; then
    err "neither HOME nor NYQ_INSTALL_DIR is set: cannot tell where to install nyq"
fi
dest_dir=${NYQ_INSTALL_DIR:-$HOME/.local/bin}

tmpdir=$(mktemp -d) || err "failed to create a temporary directory"
trap 'rm -rf "$tmpdir"' EXIT

printf 'Downloading nyq (%s) for %s...\n' "$wanted" "$target"
download "$base/$archive" > "$tmpdir/$archive" ||
    err "failed to download $base/$archive (does $wanted exist?)"
download "$base/SHA256SUMS" > "$tmpdir/SHA256SUMS" ||
    err "failed to download SHA256SUMS: refusing to install without checksum verification"

expected=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "$tmpdir/SHA256SUMS")
[ -n "$expected" ] || err "SHA256SUMS has no entry for $archive"
actual=$(sha256 "$tmpdir/$archive")
[ "$actual" = "$expected" ] || err "checksum mismatch for $archive
  expected: $expected
  actual:   $actual
The download may be incomplete or tampered with; not installing it."

tar -xzf "$tmpdir/$archive" -C "$tmpdir" || err "failed to extract $archive"
[ -f "$tmpdir/nyq" ] || err "$archive does not contain a 'nyq' binary"
version=$("$tmpdir/nyq" --version 2>/dev/null) || err "the downloaded nyq does not run on this machine"

mkdir -p "$dest_dir" 2>/dev/null ||
    err "cannot create install directory '$dest_dir': set NYQ_INSTALL_DIR to a writable location"
rm -f "$dest_dir/nyq"
cp "$tmpdir/nyq" "$dest_dir/nyq" 2>/dev/null ||
    err "cannot write to '$dest_dir/nyq': set NYQ_INSTALL_DIR to a writable location"
chmod 0755 "$dest_dir/nyq"

printf 'Installed %s to %s\n' "$version" "$dest_dir/nyq"

# The file the user's shell reads at the start; none for shells not known here.
startup_file() {
    case "${SHELL##*/}" in
        zsh) printf '%s\n' "${ZDOTDIR:-$HOME}/.zshrc" ;;
        fish) printf '%s\n' "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish" ;;
        bash)
            if [ "$os_part" != apple-darwin ]; then
                printf '%s\n' "$HOME/.bashrc"
                return
            fi
            # A login shell reads only the first of these that exists.
            for file in .bash_profile .bash_login .profile; do
                if [ -f "$HOME/$file" ]; then
                    printf '%s\n' "$HOME/$file"
                    return
                fi
            done
            printf '%s\n' "$HOME/.bash_profile"
            ;;
    esac
}

add_to_path() {
    SHELL=${SHELL:-}
    HOME=${HOME:-}
    case "${SHELL##*/}" in
        fish) line="set -gx PATH \"$dest_dir\" \$PATH" ;;
        *) line="export PATH=\"$dest_dir:\$PATH\"" ;;
    esac
    file=
    case "$dest_dir" in
        # Never write a folder's name into a script where it could be code.
        *[\"\$\`\\]*) ;;
        /*) [ -z "$HOME" ] || file=$(startup_file) ;;
    esac
    if [ -n "$file" ] && grep -qxF "$line" "$file" 2>/dev/null; then
        printf '%s already adds %s to your PATH.\n' "$file" "$dest_dir"
    elif [ -n "$file" ] && mkdir -p "$(dirname "$file")" 2>/dev/null &&
        { printf '\n# Added by the nyq installer\n%s\n' "$line" >> "$file"; } 2>/dev/null; then
        printf 'Added %s to your PATH in %s, for new terminals.\n' "$dest_dir" "$file"
    else
        printf 'hint: %s is not on your PATH. Add this line to your shell profile:\n  %s\n' "$dest_dir" "$line"
        return
    fi
    printf 'For this terminal, run:\n  %s\n' "$line"
}

case ":$PATH:" in
    *":$dest_dir:"*) ;;
    *) add_to_path ;;
esac
printf 'Run nyq to get started. Docs: https://nyq.zalthar.com/docs\n'
