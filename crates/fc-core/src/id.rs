//! Stable IDs for media, tracks and clips.
//!
//! IDs are allocated by the project and saved with it. They never change when edits are made,
//! media is relinked or a decoder changes, so caches and undo history can refer to them.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! define_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "{}"), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(self, f)
            }
        }
    };
}

define_id!(
    /// A source file known to the project (original plus any proxies).
    MediaId,
    "media#"
);
define_id!(
    /// A timeline track.
    TrackId,
    "track#"
);
define_id!(
    /// A clip on a timeline track.
    ClipId,
    "clip#"
);

/// Hands out increasing IDs. Saved with the project so IDs are never reused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdAllocator {
    next: u64,
}

impl IdAllocator {
    /// The largest ID handed out: 2^53 - 1, the largest integer every JSON reader keeps exact.
    pub const MAX: u64 = (1 << 53) - 1;

    pub fn new() -> IdAllocator {
        IdAllocator { next: 1 }
    }

    /// The ID the next call hands out.
    pub fn next_id(&self) -> u64 {
        self.next.max(1)
    }

    /// Panics past [`IdAllocator::MAX`], which takes 2^53 allocations from a fresh allocator.
    /// Code that loads saved IDs should refuse values near it.
    #[track_caller]
    fn take(&mut self) -> u64 {
        let id = self.next_id();
        assert!(id <= Self::MAX, "out of IDs");
        self.next = id + 1;
        id
    }

    pub fn media(&mut self) -> MediaId {
        MediaId(self.take())
    }

    pub fn track(&mut self) -> TrackId {
        TrackId(self.take())
    }

    pub fn clip(&mut self) -> ClipId {
        ClipId(self.take())
    }

    /// Makes sure future IDs are greater than `seen`, for example after loading a project.
    pub fn observe(&mut self, seen: u64) {
        self.next = self.next.max(seen.saturating_add(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_across_kinds() {
        let mut ids = IdAllocator::new();
        let m = ids.media();
        let t = ids.track();
        let c = ids.clip();
        assert_eq!((m.0, t.0, c.0), (1, 2, 3));
        ids.observe(10);
        assert_eq!(ids.clip().0, 11);
        assert_eq!(format!("{c}"), "clip#3");
    }

    #[test]
    fn observing_huge_ids_never_wraps_around() {
        let mut ids = IdAllocator::new();
        ids.observe(u64::MAX);
        // Used to wrap to 0 and hand out 1 again; now the allocator is exhausted instead.
        assert_eq!(ids.next_id(), u64::MAX);
        assert!(std::panic::catch_unwind(move || ids.clip()).is_err());

        let mut ids = IdAllocator::new();
        ids.observe(IdAllocator::MAX - 1);
        assert_eq!(ids.clip().0, IdAllocator::MAX);
        assert!(std::panic::catch_unwind(move || ids.track()).is_err());
        assert_eq!(IdAllocator::default().next_id(), 1);
    }
}
