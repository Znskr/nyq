//! Post-quantum key exchange for every TLS connection this program opens.
//!
//! Recorded traffic can be decrypted years later by a quantum computer when
//! the session key came from X25519 or P-256 alone. `X25519MLKEM768` (the
//! hybrid browsers and Cloudflare use) mixes in ML-KEM-768, so both have to be
//! broken. ring has no ML-KEM, so this composes rustls's ring X25519 with the
//! pure-Rust `ml-kem` crate; everything else stays on ring.
//!
//! The classical groups stay as fallbacks: a server without ML-KEM still
//! works, but that one connection is only classically safe. TLS 1.2 never uses
//! the hybrid. Certificates are still RSA/ECDSA, because no public CA issues
//! post-quantum ones; forging those needs a quantum computer at the time of
//! the connection, not later.

use ml_kem::kem::{Decapsulate, Encapsulate, Kem};
use ml_kem::{KeyExport, MlKem768, TryKeyInit};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{CipherSuite, Error, NamedGroup, PeerMisbehaved, ProtocolVersion};

const X25519_LEN: usize = 32;
const ENCAPSULATION_KEY_LEN: usize = 1184;
const CIPHERTEXT_LEN: usize = 1088;
const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// Make the post-quantum provider the process default. Harmless to call twice.
pub fn install() {
    let _ = provider().install_default();
}

/// ring's provider, offering the hybrid group and 256-bit ciphers first.
pub fn provider() -> CryptoProvider {
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups.insert(0, &HybridX25519MlKem768);
    // Stable sort: the 128-bit suites move to the end, for old servers only.
    provider.cipher_suites.sort_by_key(|suite| {
        matches!(
            suite.suite(),
            CipherSuite::TLS13_AES_128_GCM_SHA256
                | CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                | CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
        )
    });
    provider
}

/// `X25519MLKEM768`: the ML-KEM part comes first in the key shares and in the
/// shared secret, then X25519.
#[derive(Debug)]
struct HybridX25519MlKem768;

impl SupportedKxGroup for HybridX25519MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = rustls::crypto::ring::kx_group::X25519.start()?;
        let (decapsulation_key, encapsulation_key) = MlKem768::generate_keypair();
        let share = join(&encapsulation_key.to_bytes(), classical.pub_key());
        Ok(Box::new(ActiveHybrid {
            classical,
            decapsulation_key: Box::new(decapsulation_key),
            share,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let (post_quantum, classical) = split(client_share, ENCAPSULATION_KEY_LEN)?;
        let key = ml_kem::EncapsulationKey::<MlKem768>::new_from_slice(post_quantum)
            .map_err(|_| INVALID_KEY_SHARE)?;
        let classical = rustls::crypto::ring::kx_group::X25519.start_and_complete(classical)?;
        let (ciphertext, secret) = key.encapsulate();
        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: join(&ciphertext, &classical.pub_key),
            secret: SharedSecret::from(join(&secret, classical.secret.secret_bytes())),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveHybrid {
    classical: Box<dyn ActiveKeyExchange>,
    decapsulation_key: Box<ml_kem::DecapsulationKey<MlKem768>>,
    share: Vec<u8>,
}

impl ActiveKeyExchange for ActiveHybrid {
    fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
        let (post_quantum, classical) = split(server_share, CIPHERTEXT_LEN)?;
        let ciphertext: ml_kem::Ciphertext<MlKem768> =
            post_quantum.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        let classical = self.classical.complete(classical)?;
        let secret = self.decapsulation_key.decapsulate(&ciphertext);
        Ok(SharedSecret::from(join(&secret, classical.secret_bytes())))
    }

    // Lets rustls send a plain X25519 share too, so a server without ML-KEM
    // answers without an extra round trip.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((self.classical.group(), self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        server_share: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.classical.complete(server_share)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

fn join(post_quantum: &[u8], classical: &[u8]) -> Vec<u8> {
    [post_quantum, classical].concat()
}

fn split(share: &[u8], post_quantum_len: usize) -> Result<(&[u8], &[u8]), Error> {
    if share.len() != post_quantum_len + X25519_LEN {
        return Err(INVALID_KEY_SHARE);
    }
    Ok(share.split_at(post_quantum_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hybrid_is_preferred_and_classical_groups_remain() {
        let provider = provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(groups[0], NamedGroup::X25519MLKEM768);
        assert!(groups.contains(&NamedGroup::X25519));
        assert!(groups.contains(&NamedGroup::secp256r1));
        let first = provider.cipher_suites[0].suite();
        assert_eq!(first, CipherSuite::TLS13_AES_256_GCM_SHA384);
        let last = provider.cipher_suites.last().unwrap().suite();
        assert!(format!("{last:?}").contains("AES_128"), "{last:?}");
    }

    #[test]
    fn both_sides_agree_and_the_shares_have_the_standard_sizes() {
        let group = HybridX25519MlKem768;
        let client = group.start().unwrap();
        assert_eq!(client.pub_key().len(), 1184 + 32);
        let server = group.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.pub_key.len(), 1088 + 32);
        let secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
        assert_eq!(secret.secret_bytes().len(), 64);
    }

    #[test]
    fn shares_of_the_wrong_size_are_refused() {
        let group = HybridX25519MlKem768;
        assert!(group.start_and_complete(&[0; 1184 + 31]).is_err());
        assert!(group.start().unwrap().complete(&[0; 1088 + 33]).is_err());
    }
}
