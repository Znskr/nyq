#!/usr/bin/env bash
# Sign a release and publish it. The Release workflow leaves a draft; nyq only
# upgrades to a release signed here, and the keys never go to GitHub.
#
#   scripts/sign-release.sh v0.0.4               # sign the draft, then publish it
#   scripts/sign-release.sh --files VERSION DIR  # sign DIR/SHA256SUMS, no upload
#
# Needs OpenSSL 3.5 or newer and gh. Keys: $NYQ_RELEASE_KEYS, by default
# ~/.local/share/seasnoke/keys (nyq-release-ed25519.pem, nyq-release-mldsa.pem).
set -euo pipefail

repo="${NYQ_REPO:-Znskr/nyq}"
keys="${NYQ_RELEASE_KEYS:-$HOME/.local/share/seasnoke/keys}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

die() { echo "error: $*" >&2; exit 1; }

# sign VERSION DIR: the message layout is in src/release_signature.rs.
sign() {
    local version="$1" dir="$2" kind name key spki
    { printf 'nyq release %s\n' "$version"; cat "$dir/SHA256SUMS"; } > "$work/message"
    for kind in "ed25519 32 ed25519" "mldsa 1952 mldsa65"; do
        read -r key spki name <<< "$kind"
        key="$keys/nyq-release-$key.pem"
        [ -r "$key" ] || die "missing key $key"
        # A signature nyq would refuse is worse than none.
        [ "$(openssl pkey -in "$key" -pubout -outform DER | tail -c "$spki" | base64 -w0)" \
            = "$(cat "$root/src/release_keys/$name.pub")" ] ||
            die "$key does not match src/release_keys/$name.pub"
        openssl pkeyutl -sign -rawin -inkey "$key" -in "$work/message" -out "$work/signature"
        base64 -w0 "$work/signature" > "$dir/SHA256SUMS.$name"
    done
}

if [ "${1:-}" = --files ]; then
    [ $# -eq 3 ] || die "usage: $0 --files VERSION DIR"
    sign "$2" "$3"
    exit 0
fi

tag="${1:-}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+ ]] || die "usage: $0 vX.Y.Z"
version="${tag#v}"
cargo_version="$(git -C "$root" show "$tag:Cargo.toml" | sed -n 's/^version = "\(.*\)"/\1/p' | head -1)"
[ "$cargo_version" = "$version" ] || die "$tag has version $cargo_version in Cargo.toml"

mkdir "$work/dist"
gh release download "$tag" --repo "$repo" --dir "$work/dist"
(cd "$work/dist" && sha256sum --check --strict SHA256SUMS)
for archive in "$work"/dist/nyq-*; do
    grep -qF "  $(basename "$archive")" "$work/dist/SHA256SUMS" ||
        die "$(basename "$archive") is not in SHA256SUMS"
done
sign "$version" "$work/dist"
gh release upload "$tag" --repo "$repo" --clobber \
    "$work/dist/SHA256SUMS.ed25519" "$work/dist/SHA256SUMS.mldsa65"
gh release edit "$tag" --repo "$repo" --draft=false
echo "$tag is signed and published"
