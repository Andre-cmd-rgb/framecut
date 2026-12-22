//! Whether sound can play, for telling the user.
//!
//! Playback goes on without a sound output (see `audio.rs`), so something has to say that it
//! is silent and why. The audio thread knows: it opens the output when a timeline with sound
//! first plays, and tries again at every start until one works.

use std::sync::{Mutex, MutexGuard};

/// The sound output, as the audio thread last found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundOutput {
    Works,
    /// No output could be opened, or the one in use is gone and nothing took its place. Why.
    Missing(String),
}

type Listener = Box<dyn Fn(SoundOutput) + Send + Sync>;

/// Passes what the audio thread finds to the listener.
#[derive(Default)]
pub(crate) struct SoundReport {
    listener: Mutex<Option<Listener>>,
}

impl SoundReport {
    fn lock(&self) -> MutexGuard<'_, Option<Listener>> {
        self.listener.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn listen(&self, listener: impl Fn(SoundOutput) + Send + Sync + 'static) {
        *self.lock() = Some(Box::new(listener));
    }

    /// Called with every try to open an output, so a listener also hears that trying again
    /// didn't help.
    pub fn found(&self, output: SoundOutput) {
        if let Some(l) = &*self.lock() {
            l(output);
        }
    }
}
