//! The credential key of the live Harness model-list cache (#1251, hub #6297).
//!
//! The cache keeps one list per credential. Its map key used to be
//! `SecretString::fingerprint`: eight hex characters of an unkeyed SHA-256 of
//! the API key, which anyone holding the map key could test against a list of
//! candidate keys offline. The key is now `HMAC-SHA256(pepper, key)` where the
//! pepper is 32 random bytes drawn from the operating system once per
//! [`Pepper`] (one per `LiveCatalog`, so one per daemon process).
//!
//! The pepper lives only in process memory, inside the catalog that owns it. It
//! has no `Clone`, `Serialize`, `Display` or revealing `Debug`; no method hands
//! its bytes out; nothing logs it. It is never written to disk, an RPC, an event
//! or an Issue: a restart draws a new one, which only costs one refetch.
//!
//! Fail safe: when the operating system cannot supply random bytes there is no
//! pepper, [`Pepper::generate`] returns `None`, and the catalog caches nothing
//! for a keyed credential. It never falls back to a constant, a weaker or an
//! unkeyed key.

use rand::{TryRngCore, rngs::OsRng};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const PEPPER_BYTES: usize = 32;
/// SHA-256 block size, the HMAC key padding width (RFC 2104).
const BLOCK_BYTES: usize = 64;
/// Domain separation: the pepper is only ever used for this one purpose.
const CONTEXT: &[u8] = b"rsid.harness.live-list.credential-key.v1\0";

/// The per-process secret that keys the credential digest. Zeroed on drop.
pub(super) struct Pepper(Zeroizing<[u8; PEPPER_BYTES]>);

impl std::fmt::Debug for Pepper {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Pepper(<redacted>)")
    }
}

impl Pepper {
    /// A fresh pepper from the OS random source, or `None` when it fails (never
    /// a substitute value).
    pub(super) fn generate() -> Option<Self> {
        let mut bytes = Zeroizing::new([0_u8; PEPPER_BYTES]);
        OsRng.try_fill_bytes(&mut *bytes).ok()?;
        // An all-zero draw is indistinguishable from an unfilled buffer.
        if bytes.iter().all(|byte| *byte == 0) {
            return None;
        }
        Some(Self::from_bytes(bytes))
    }

    /// The cache key of `credential`: lowercase hex HMAC-SHA256, 64 characters.
    /// The credential is fed to the hash in place; no second copy is made.
    pub(super) fn credential_key(&self, credential: &str) -> String {
        hex::encode(hmac_sha256(&*self.0, &[CONTEXT, credential.as_bytes()]))
    }

    /// A pepper over `bytes`. Production passes only the OS draw of
    /// [`Self::generate`]; the tests pass fixed bytes.
    pub(super) fn from_bytes(bytes: Zeroizing<[u8; PEPPER_BYTES]>) -> Self {
        Self(bytes)
    }
}

/// HMAC-SHA256 (RFC 2104) over the `sha2` digest this crate already uses. The
/// message is the concatenation of `parts`. The key-derived blocks are zeroed
/// on drop.
fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = Zeroizing::new([0_u8; BLOCK_BYTES]);
    if key.len() > BLOCK_BYTES {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = Zeroizing::new([0x36_u8; BLOCK_BYTES]);
    let mut outer_pad = Zeroizing::new([0x5c_u8; BLOCK_BYTES]);
    for index in 0..BLOCK_BYTES {
        inner_pad[index] ^= block[index];
        outer_pad[index] ^= block[index];
    }
    let mut inner = Sha256::new();
    inner.update(&inner_pad[..]);
    for part in parts {
        inner.update(part);
    }
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&outer_pad[..]);
    outer.update(inner_digest);
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "synthetic-credential-a-1251";
    const KEY_B: &str = "synthetic-credential-b-1251";

    fn pepper(byte: u8) -> Pepper {
        Pepper::from_bytes(Zeroizing::new([byte; PEPPER_BYTES]))
    }

    /// RFC 4231 test cases 1, 2, 6 (key longer than the block size) and 7 (long
    /// key and long data).
    #[test]
    fn hmac_sha256_matches_the_rfc_4231_vectors() {
        let case = |key: &[u8], data: &[u8]| hex::encode(hmac_sha256(key, &[data]));
        assert_eq!(
            case(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            case(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            case(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        assert_eq!(
            case(
                &[0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than \
                  block-size data. The key needs to be hashed before being used by the \
                  HMAC algorithm."
            ),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
    }

    /// Feeding the message in pieces is the same as one buffer, and the keyed
    /// fingerprint is the HMAC of `CONTEXT || credential` (pinned against an
    /// independent `openssl dgst -sha256 -mac HMAC` run, synthetic inputs only).
    #[test]
    fn the_credential_key_is_unchanged_by_incremental_hashing() {
        let whole = hex::encode(hmac_sha256(b"Jefe", &[b"what do ya want for nothing?"]));
        let split = hex::encode(hmac_sha256(
            b"Jefe",
            &[b"what do ya ", b"", b"want for nothing?"],
        ));
        assert_eq!(whole, split);
        assert_eq!(
            pepper(7).credential_key(KEY_A),
            "3c9925f9bb091c7cc325c5209f7a16e488dfb3cf10390de5a621ebd9c008d440"
        );
    }

    #[test]
    fn one_pepper_gives_one_key_per_credential() {
        let pepper = pepper(7);
        assert_eq!(pepper.credential_key(KEY_A), pepper.credential_key(KEY_A));
        assert_ne!(pepper.credential_key(KEY_A), pepper.credential_key(KEY_B));
        let key = pepper.credential_key(KEY_A);
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    /// The point of the pepper: the key is not the unkeyed digest, and another
    /// pepper (another process) gives another key.
    #[test]
    fn the_key_depends_on_the_pepper_and_is_not_the_plain_fingerprint() {
        let one = pepper(1).credential_key(KEY_A);
        let two = pepper(2).credential_key(KEY_A);
        assert_ne!(one, two);
        let plain = hex::encode(Sha256::digest(KEY_A.as_bytes()));
        assert_ne!(one, plain);
        assert!(!one.starts_with(&crate::vault::secret::fingerprint(KEY_A)));
    }

    #[test]
    fn a_generated_pepper_is_random_and_its_debug_output_reveals_nothing() {
        let first = Pepper::generate().expect("the OS random source works in tests");
        let second = Pepper::generate().expect("the OS random source works in tests");
        assert_ne!(first.credential_key(KEY_A), second.credential_key(KEY_A));
        let shown = format!("{first:?}");
        assert_eq!(shown, "Pepper(<redacted>)");
        assert!(!shown.contains(&hex::encode(&first.0[..])));
    }
}
