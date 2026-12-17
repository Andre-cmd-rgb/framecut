//! A small stable hash for cache keys and file fingerprints.
//!
//! FNV-1a with a 128-bit state: simple, fast enough for a mebibyte, and identical on every
//! platform and Rust version (unlike `std`'s `DefaultHasher`), so keys written to disk stay
//! valid across builds. Not cryptographic; it only has to tell different inputs apart.

const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Fnv128(u128);

impl Fnv128 {
    pub fn new() -> Fnv128 {
        Fnv128(OFFSET)
    }

    pub fn update(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u128::from(b);
            h = h.wrapping_mul(PRIME);
        }
        self.0 = h;
    }

    /// The hash as 32 lowercase hex digits.
    pub fn hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

/// 32 hex digits identifying `bytes`.
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    let mut h = Fnv128::new();
    h.update(bytes);
    h.hex()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_reference_vectors() {
        // From the FNV reference test suite (FNV-1a, 128 bits).
        assert_eq!(hex_digest(b""), "6c62272e07bb014262b821756295c58d");
        assert_eq!(hex_digest(b"a"), "d228cb696f1a8caf78912b704e4a8964");
    }

    #[test]
    fn incremental_equals_one_shot() {
        let mut h = Fnv128::new();
        h.update(b"proxy/");
        h.update(b"A001_06150832_C075.mov");
        assert_eq!(h.hex(), hex_digest(b"proxy/A001_06150832_C075.mov"));
        assert_ne!(hex_digest(b"ab"), hex_digest(b"ba"));
    }
}
