//! A small stable hash for cache file names.
//!
//! FNV-1a with a 128-bit state: identical on every platform and Rust version (unlike `std`'s
//! `DefaultHasher`), so names written to disk stay valid across builds. Not cryptographic; the
//! full key is stored in each file and compared on load, so a collision only costs a miss.

const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// 32 lowercase hex digits identifying `bytes`.
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    let mut h = OFFSET;
    for &b in bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}")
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
}
