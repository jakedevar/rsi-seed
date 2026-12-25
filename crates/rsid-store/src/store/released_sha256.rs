use sha2::Digest as _;
use std::fmt;

#[derive(Clone, Default)]
pub(crate) struct Sha256(sha2::Sha256);

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn update(&mut self, data: impl AsRef<[u8]>) {
        self.0.update(data);
    }

    pub(crate) fn finalize(self) -> LowerHexDigest {
        LowerHexDigest(self.0.finalize().into())
    }
}

pub(crate) struct LowerHexDigest([u8; 32]);

impl fmt::LowerHex for LowerHexDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn released_section_hex_matches_the_sha2_digest_7829() {
        use super::Sha256;
        use sha2::Digest as _;
        let mut hash = Sha256::new();
        hash.update(b"table\0");
        hash.update([0xff]);
        let expected = hex::encode(sha2::Sha256::digest(b"table\0\xff"));
        assert_eq!(
            format!("sha256:{:x}", hash.finalize()),
            format!("sha256:{expected}")
        );
        assert_eq!(
            format!("{:x}", Sha256::new().finalize()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
