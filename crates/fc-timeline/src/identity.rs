//! Project identity and a stable content hash.

use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Which project this is, whatever its file is called: a UUID saved in the file
/// (`project_id`), made once when the project is created and kept by every save.
///
/// Save As makes a new project: give the copy a new identity ([`ProjectId::new`] and
/// [`crate::Project::set_id`]), so the two files never claim each other's recovery copies.
/// Copying the file outside Framecut copies its identity too, so tell projects apart by
/// identity *and* path where both matter.
///
/// A file saved before format 1.3 has none; loading derives one from the file's contents, so
/// reading the same file twice gives the same identity until it is saved with one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectId(u128);

impl ProjectId {
    /// No identity: what a damaged or missing `project_id` reads as before loading replaces it.
    pub(crate) const NIL: ProjectId = ProjectId(0);

    /// A new random identity (a version 4 UUID).
    ///
    /// The bits come from the standard library's randomly keyed hasher (seeded by the
    /// system's random source), mixed with the time, the process and a counter: unique, not
    /// secret.
    // No `Default`: a default identity would be a shared one.
    #[allow(clippy::new_without_default)]
    pub fn new() -> ProjectId {
        let bits = (u128::from(random_u64(1)) << 64) | u128::from(random_u64(2));
        ProjectId(with_version(bits, 4))
    }

    /// The identity of a file saved without one: a version 8 UUID made from a hash of its
    /// contents.
    pub(crate) fn derived(bytes: &[u8]) -> ProjectId {
        let bits = (u128::from(stable_hash(bytes, 0x5EED_0001)) << 64)
            | u128::from(stable_hash(bytes, 0x5EED_0002));
        ProjectId(with_version(bits, 8))
    }

    pub(crate) fn is_nil(self) -> bool {
        self.0 == 0
    }

    /// The 128 bits, as in the UUID's text form read left to right.
    pub fn as_u128(self) -> u128 {
        self.0
    }
}

/// Sets the UUID version and the RFC 9562 variant bits.
fn with_version(bits: u128, version: u128) -> u128 {
    let bits = (bits & !(0xF << 76)) | (version << 76);
    (bits & !(0b11 << 62)) | (0b10 << 62)
}

/// 64 random-looking bits. `RandomState` is keyed from the system's random source once per
/// thread and changes key on every call; hashing the time, the process and a counter with it
/// makes every call different.
pub(crate) fn random_u64(salt: u64) -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(salt);
    h.write_u64(CALLS.fetch_add(1, Ordering::Relaxed));
    h.write_u32(std::process::id());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    h.write_u128(now);
    let local = 0u8;
    h.write_usize((&raw const local).addr());
    h.finish()
}

impl fmt::Display for ProjectId {
    /// The UUID's hyphenated lowercase form: `3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7b`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            b >> 96,
            (b >> 80) & 0xFFFF,
            (b >> 64) & 0xFFFF,
            (b >> 48) & 0xFFFF,
            b & 0xFFFF_FFFF_FFFF
        )
    }
}

impl fmt::Debug for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProjectId({self})")
    }
}

/// Why text is not a project identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidProjectId;

impl fmt::Display for InvalidProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a project identity (a UUID such as 3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7b)")
    }
}

impl std::error::Error for InvalidProjectId {}

impl FromStr for ProjectId {
    type Err = InvalidProjectId;

    /// Reads the hyphenated form [`ProjectId`] displays as, in either case. The nil UUID is
    /// not an identity.
    fn from_str(s: &str) -> Result<ProjectId, InvalidProjectId> {
        let groups: Vec<&str> = s.split('-').collect();
        let lengths = [8, 4, 4, 4, 12];
        if groups.len() != lengths.len()
            || groups
                .iter()
                .zip(lengths)
                .any(|(g, n)| g.len() != n || !g.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return Err(InvalidProjectId);
        }
        let hex: String = groups.concat();
        match u128::from_str_radix(&hex, 16) {
            Ok(0) | Err(_) => Err(InvalidProjectId),
            Ok(bits) => Ok(ProjectId(bits)),
        }
    }
}

impl Serialize for ProjectId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ProjectId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<ProjectId, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Reads a saved `project_id`, taking anything that is not one (a damaged value) as none, so
/// loading gives the project a derived identity instead of refusing the file.
pub(crate) fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<ProjectId, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(value
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(ProjectId::NIL))
}

/// A 64-bit hash of `bytes` that never changes between builds or platforms, for telling file
/// contents apart (not for security). Eight bytes at a time; every step is invertible, so two
/// inputs of the same length that differ in one 8-byte word never collide.
pub(crate) fn stable_hash(bytes: &[u8], seed: u64) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mix = |h: u64, word: u64| {
        let h = (h ^ word).wrapping_mul(K);
        h ^ (h >> 29)
    };
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mut h = mix(seed, len);
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        h = mix(h, u64::from_le_bytes(*word));
    }
    if !rest.is_empty() {
        let mut w = [0; 8];
        w[..rest.len()].copy_from_slice(rest);
        h = mix(h, u64::from_le_bytes(w));
    }
    // SplitMix64's finalizer.
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_v4_unique_and_round_trip() {
        let ids: Vec<ProjectId> = (0..1000).map(|_| ProjectId::new()).collect();
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        for id in &ids {
            let text = id.to_string();
            assert_eq!(text.len(), 36);
            assert_eq!(&text[14..15], "4", "{text}");
            assert!(matches!(&text[19..20], "8" | "9" | "a" | "b"), "{text}");
            assert_eq!(text.parse::<ProjectId>(), Ok(*id));
            assert_eq!(text.to_uppercase().parse::<ProjectId>(), Ok(*id));
        }
    }

    #[test]
    fn derived_ids_are_stable_v8() {
        let a = ProjectId::derived(b"{\"format_version\":{\"major\":1,\"minor\":2}}");
        assert_eq!(
            a,
            ProjectId::derived(b"{\"format_version\":{\"major\":1,\"minor\":2}}")
        );
        assert_ne!(
            a,
            ProjectId::derived(b"{\"format_version\":{\"major\":1,\"minor\":1}}")
        );
        assert_eq!(&a.to_string()[14..15], "8");
    }

    #[test]
    fn malformed_ids_are_refused() {
        for text in [
            "",
            "00000000-0000-0000-0000-000000000000",
            "3f2a9c1b5d7e4f608a1b2c3d4e5f6a7b",
            "3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7",
            "3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7g",
            "+f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7b",
            "3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7b-",
        ] {
            assert_eq!(text.parse::<ProjectId>(), Err(InvalidProjectId), "{text:?}");
        }
    }

    #[test]
    fn the_hash_sees_every_byte_and_the_length() {
        let base = b"{\"format_version\":{\"major\":1,\"minor\":3},\"media\":[]}".to_vec();
        let h = stable_hash(&base, 7);
        for i in 0..base.len() {
            let mut changed = base.clone();
            changed[i] ^= 0x01;
            assert_ne!(stable_hash(&changed, 7), h, "byte {i}");
            changed[i] ^= 0x81;
            assert_ne!(stable_hash(&changed, 7), h, "byte {i}");
        }
        assert_ne!(stable_hash(&base[..base.len() - 1], 7), h);
        assert_ne!(stable_hash(b"\0", 7), stable_hash(b"", 7), "length counts");
    }
}
