//! Sound that keeps coming too late, for telling the user.
//!
//! A drive that is too slow for the sound of its files leaves gaps: what is queued for the
//! device runs out while the next part is still being read (`audio.rs`). One gap is nothing
//! to talk about, a drive may have been asleep. Several are, once: an episode begins with the
//! gap that makes them many and ends when sound has played for a while without any. Stops,
//! jumps and starts in between don't end it.

use std::path::PathBuf;

/// Files that aren't read in time for their sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LateSound {
    /// The sound keeps having gaps. The file it waited for.
    Gaps(PathBuf),
    /// The same, and it was given up: video plays without sound until the next start.
    GivenUp(PathBuf),
    /// Sound has played without gaps for a while, or its project was closed.
    Over,
}

/// So many gaps are an episode...
const OFTEN: u32 = 3;
/// ...unless sound played without any for this many wakes of the audio thread in between
/// (half a minute), which also ends one.
const CALM_WAKES: u32 = 300;

/// Counts gaps. Each call returns what to tell the user, if that is new.
#[derive(Debug, Default)]
pub(crate) struct Lateness {
    gaps: u32,
    calm_wakes: u32,
    /// What the user was told, while the episode lasts.
    told: Option<LateSound>,
}

impl Lateness {
    fn tell(&mut self, news: LateSound) -> Option<LateSound> {
        self.told = Some(news.clone());
        Some(news)
    }

    /// The sound ran out while `file` was being read.
    pub fn gap(&mut self, file: PathBuf) -> Option<LateSound> {
        self.calm_wakes = 0;
        self.gaps = self.gaps.saturating_add(1);
        if self.gaps < OFTEN || self.told.is_some() {
            return None;
        }
        self.tell(LateSound::Gaps(file))
    }

    /// Playback goes on silently, after waiting for `file` too often.
    pub fn gave_up(&mut self, file: PathBuf) -> Option<LateSound> {
        self.calm_wakes = 0;
        self.tell(LateSound::GivenUp(file))
    }

    /// Sound plays again after a start.
    pub fn started(&mut self) -> Option<LateSound> {
        match self.told.take() {
            Some(LateSound::GivenUp(file)) => self.tell(LateSound::Gaps(file)),
            told => {
                self.told = told;
                None
            }
        }
    }

    /// The thread woke while sound plays, and there was no gap since it last did.
    pub fn calm(&mut self) -> Option<LateSound> {
        self.calm_wakes = self.calm_wakes.saturating_add(1);
        if self.calm_wakes < CALM_WAKES {
            return None;
        }
        self.forget()
    }

    /// Starts anew.
    pub fn forget(&mut self) -> Option<LateSound> {
        let told = std::mem::take(self).told;
        told.map(|_| LateSound::Over)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> PathBuf {
        PathBuf::from("E:/talk.mov")
    }

    #[test]
    fn gaps_are_told_once_when_they_keep_coming() {
        let mut l = Lateness::default();
        assert_eq!(l.gap(file()), None);
        assert_eq!(l.gap(file()), None);
        assert_eq!(l.gap(file()), Some(LateSound::Gaps(file())));
        for _ in 0..50 {
            assert_eq!(l.gap("E:/other.mov".into()), None, "once per episode");
        }
        // It ends with a while of sound without gaps, and is then told again.
        for _ in 1..CALM_WAKES {
            assert_eq!(l.calm(), None);
        }
        assert_eq!(l.gap(file()), None);
        for _ in 1..CALM_WAKES {
            assert_eq!(l.calm(), None, "the gap started the while anew");
        }
        assert_eq!(l.calm(), Some(LateSound::Over));
        assert_eq!(l.calm(), None);
        assert_eq!((l.gap(file()), l.gap(file())), (None, None));
        assert_eq!(l.gap(file()), Some(LateSound::Gaps(file())));
        assert_eq!(l.forget(), Some(LateSound::Over));
        assert_eq!(l.forget(), None);
    }

    #[test]
    fn a_gap_now_and_then_is_not_told() {
        let mut l = Lateness::default();
        for _ in 0..20 {
            assert_eq!((l.gap(file()), l.gap(file())), (None, None));
            for _ in 0..CALM_WAKES {
                assert_eq!(l.calm(), None);
            }
        }
    }

    #[test]
    fn sound_that_was_given_up_is_told_until_it_plays_again() {
        let mut l = Lateness::default();
        assert_eq!(l.started(), None);
        assert_eq!(l.gave_up(file()), Some(LateSound::GivenUp(file())));
        assert_eq!(l.started(), Some(LateSound::Gaps(file())));
        assert_eq!(l.started(), None);
        assert_eq!(l.gap(file()), None);
    }
}
