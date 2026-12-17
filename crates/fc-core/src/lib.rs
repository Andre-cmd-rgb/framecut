//! Shared basic types for Framecut.
//!
//! Everything here is plain, platform-independent Rust. Other crates use these types at
//! their boundaries, so changes here are shared-contract changes (see `AGENTS.md`).

pub mod id;
pub mod rational;
pub mod time;

pub use id::{ClipId, IdAllocator, MediaId, TrackId};
pub use rational::{Rational, RationalError};
pub use time::{FrameRate, Rounding, Time, TimeBase};
