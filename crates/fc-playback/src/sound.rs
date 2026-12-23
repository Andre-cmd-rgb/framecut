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

type Listener<T> = Box<dyn Fn(T) + Send + Sync>;

/// Passes what the audio thread finds to the listener.
pub(crate) struct SoundReport<T> {
    listener: Mutex<Option<Listener<T>>>,
}

impl<T> Default for SoundReport<T> {
    fn default() -> Self {
        SoundReport {
            listener: Mutex::default(),
        }
    }
}

impl<T> SoundReport<T> {
    fn lock(&self) -> MutexGuard<'_, Option<Listener<T>>> {
        self.listener.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn listen(&self, listener: impl Fn(T) + Send + Sync + 'static) {
        *self.lock() = Some(Box::new(listener));
    }

    /// For an output, called with every try to open one, so a listener also hears that trying
    /// again didn't help.
    pub fn found(&self, what: T) {
        if let Some(l) = &*self.lock() {
            l(what);
        }
    }
}
