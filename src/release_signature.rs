//! Release signatures. Every release's `SHA256SUMS` is signed on the
//! maintainer's machine (scripts/sign-release.sh), so a copy of nyq only
//! accepts an upgrade that machine approved, whatever GitHub serves.
//!
//! Two signatures are required: Ed25519, and ML-DSA-65 for the day a quantum
//! computer can forge the first. Both cover the version as well as the
//! checksums, so an old release cannot be passed off as a new one.

use anyhow::{Context, Result};
use base64::Engine as _;

/// Release asset names, next to `SHA256SUMS`.
pub(crate) const ED25519_ASSET: &str = "SHA256SUMS.ed25519";
pub(crate) const MLDSA_ASSET: &str = "SHA256SUMS.mldsa65";

const ED25519_KEY: &str = include_str!("release_keys/ed25519.pub");
const MLDSA_KEY: &str = include_str!("release_keys/mldsa65.pub");

fn decode(text: &str) -> Result<Vec<u8>> {
    Ok(base64::engine::general_purpose::STANDARD.decode(text.trim())?)
}

/// The signed bytes: a line naming the version, then `SHA256SUMS` as is.
fn message(version: &str, sums: &[u8]) -> Vec<u8> {
    let mut message = format!("nyq release {version}\n").into_bytes();
    message.extend_from_slice(sums);
    message
}

/// Check both signatures over `sums` for `version` (without the `v`).
pub(crate) fn verify(version: &str, sums: &[u8], ed25519: &[u8], mldsa: &[u8]) -> Result<()> {
    let message = message(version, sums);
    verify_ed25519(&message, ed25519).context("the release's Ed25519 signature is not valid")?;
    verify_mldsa(&message, mldsa).context("the release's ML-DSA-65 signature is not valid")
}

fn verify_ed25519(message: &[u8], signature: &[u8]) -> Result<()> {
    use ed25519_dalek::{Signature, VerifyingKey};
    let key: [u8; 32] = decode(ED25519_KEY)?
        .try_into()
        .ok()
        .context("the built-in key is damaged")?;
    let signature = decode(std::str::from_utf8(signature)?)?;
    let signature = Signature::from_slice(&signature)
        .ok()
        .context("malformed signature")?;
    VerifyingKey::from_bytes(&key)
        .ok()
        .context("the built-in key is damaged")?
        .verify_strict(message, &signature)
        .ok()
        .context("signature mismatch")
}

fn verify_mldsa(message: &[u8], signature: &[u8]) -> Result<()> {
    use ml_dsa::{EncodedVerifyingKey, MlDsa65, Signature, Verifier, VerifyingKey};
    let key = EncodedVerifyingKey::<MlDsa65>::try_from(decode(MLDSA_KEY)?.as_slice())
        .ok()
        .context("the built-in key is damaged")?;
    let signature = decode(std::str::from_utf8(signature)?)?;
    let signature = Signature::<MlDsa65>::try_from(signature.as_slice())
        .ok()
        .context("malformed signature")?;
    VerifyingKey::<MlDsa65>::decode(&key)
        .verify(message, &signature)
        .ok()
        .context("signature mismatch")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made by scripts/sign-release.sh with the real keys, for a version that
    // will never be released.
    const VERSION: &str = "0.0.0-signature-test";
    const SUMS: &[u8] = include_bytes!("../tests/fixtures/release_signature/SHA256SUMS");
    const ED25519: &[u8] = include_bytes!("../tests/fixtures/release_signature/SHA256SUMS.ed25519");
    const MLDSA: &[u8] = include_bytes!("../tests/fixtures/release_signature/SHA256SUMS.mldsa65");

    #[test]
    fn signatures_from_the_release_script_are_accepted() {
        verify(VERSION, SUMS, ED25519, MLDSA).unwrap();
    }

    #[test]
    fn anything_else_is_refused() {
        let mut other = SUMS.to_vec();
        other[0] ^= 1;
        assert!(verify(VERSION, &other, ED25519, MLDSA).is_err());
        // An old release relabelled as a newer one.
        assert!(verify("9.9.9", SUMS, ED25519, MLDSA).is_err());
        assert!(verify(VERSION, SUMS, b"", MLDSA).is_err());
        assert!(verify(VERSION, SUMS, MLDSA, ED25519).is_err());
    }

    #[test]
    fn each_signature_is_checked_on_its_own() {
        let good = message(VERSION, SUMS);
        verify_ed25519(&good, ED25519).unwrap();
        verify_mldsa(&good, MLDSA).unwrap();
        let bad = message("9.9.9", SUMS);
        assert!(verify_ed25519(&bad, ED25519).is_err());
        assert!(verify_mldsa(&bad, MLDSA).is_err());
    }
}
