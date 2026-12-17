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
    pub fn new() -> IdAllocator {
        IdAllocator { next: 1 }
    }

    fn take(&mut self) -> u64 {
        let id = self.next.max(1);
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
        self.next = self.next.max(seen + 1);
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
}
