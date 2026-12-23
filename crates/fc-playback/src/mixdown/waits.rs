//! How long mixing waited for its files, and for which one longest.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::program::Source;

#[derive(Debug, Default)]
pub(crate) struct Waits {
    total: Duration,
    longest: Option<(Duration, Arc<Source>)>,
}

impl Waits {
    /// `source` was opened, sought or read since `since`.
    pub fn note(&mut self, source: &Arc<Source>, since: Instant) {
        let waited = since.elapsed();
        self.total += waited;
        if self.longest.as_ref().is_none_or(|(most, _)| waited > *most) {
            self.longest = Some((waited, Arc::clone(source)));
        }
    }

    /// The file it waited for longest, if all of it took at least `long`. Counts anew.
    pub fn take(&mut self, long: Duration) -> Option<PathBuf> {
        let waits = std::mem::take(self);
        let (_, source) = waits.longest.filter(|_| waits.total >= long)?;
        Some(source.path.clone())
    }
}
