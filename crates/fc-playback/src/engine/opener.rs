//! The opener's two threads: the slow work ahead of the decode thread.
//!
//! One resolves media to files (which may probe them) and opens and positions decoders for
//! upcoming cuts; the other loads LUT files. The decode thread takes their answers between
//! frames; it waits for one only when it reached a clip whose media or decoder is being
//! prepared right then, since starting over would take longer and cost a second decoder, or
//! whose first look needs a LUT. Media and decoders the opener hasn't started on, busy with
//! something else, the decode thread takes back and does itself.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use fc_core::MediaId;
use fc_media::DecodeControl;
use fc_power::PreviewCeiling;

use super::Shared;
use crate::grade::same_lut;
use crate::plan::{OpenJob, OpenReply, RunId, open_run};
use crate::resolve::{ResolvedSource, SourceResolver};

/// A media to resolve. `revision` counts the decode thread's resolvers and ceilings: answers
/// for an older one are of no use.
#[derive(Debug, Clone)]
pub(super) struct Lookup {
    pub media: MediaId,
    pub revision: u64,
    pub resolver: Arc<dyn SourceResolver>,
    pub ceiling: PreviewCeiling,
}

#[derive(Debug)]
enum Task {
    Resolve(Lookup),
    Open(Box<OpenJob>),
}

#[derive(Debug)]
pub(super) enum Reply {
    Resolved {
        media: MediaId,
        revision: u64,
        source: Option<Box<ResolvedSource>>,
    },
    Opened(Box<OpenReply>),
    LutLoaded,
}

#[derive(Debug, Default)]
struct Desk {
    tasks: VecDeque<Task>,
    /// The media being resolved now, or resolved and not taken by the decode thread yet.
    resolving: Vec<(MediaId, u64)>,
    /// LUTs asked for and not loaded yet, the one asked for last first in line.
    luts: Vec<PathBuf>,
    replies: Vec<Reply>,
    /// The thread ended or is about to; nothing more is answered.
    closed: bool,
}

#[derive(Debug, Default)]
pub(super) struct Opener {
    desk: Mutex<Desk>,
    /// A task came in.
    work: Condvar,
    /// A LUT was asked for.
    lut_work: Condvar,
    /// A reply is ready, or work was cancelled: for the decode thread waiting in the middle of
    /// a frame.
    answered: Condvar,
}

/// What waiting for the opener ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Waited {
    Answered,
    Cancelled,
    /// The opener is gone: no answer will come.
    Closed,
}

impl Opener {
    /// Whether `path` is still to be loaded.
    #[cfg(test)]
    pub fn loads_lut(&self, path: &std::path::Path) -> bool {
        self.desk().luts.iter().any(|p| p == path)
    }

    /// How many tasks it hasn't started on.
    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.desk().tasks.len()
    }

    fn desk(&self) -> MutexGuard<'_, Desk> {
        self.desk.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Resolves `lookup` ahead, once per media and revision.
    pub fn resolve(&self, lookup: Lookup) {
        let key = (lookup.media, lookup.revision);
        let mut desk = self.desk();
        let asked = desk.resolving.contains(&key)
            || desk
                .tasks
                .iter()
                .any(|t| matches!(t, Task::Resolve(l) if (l.media, l.revision) == key));
        if asked || desk.closed {
            return;
        }
        desk.tasks.push_back(Task::Resolve(lookup));
        drop(desk);
        self.work.notify_one();
    }

    /// The decode thread needs `media` now. Whether its answer is on the way; if not, it is no
    /// longer asked for and the caller resolves it.
    pub fn is_resolving(&self, media: MediaId, revision: u64) -> bool {
        let mut desk = self.desk();
        if desk.resolving.contains(&(media, revision)) && !desk.closed {
            return true;
        }
        desk.tasks
            .retain(|t| !matches!(t, Task::Resolve(l) if l.media == media));
        false
    }

    /// Prepares a decoder. Gives the job back when the opener is gone.
    pub fn open(&self, job: OpenJob) -> Result<(), Box<OpenJob>> {
        let job = Box::new(job);
        let mut desk = self.desk();
        if desk.closed {
            return Err(job);
        }
        desk.tasks.push_back(Task::Open(job));
        drop(desk);
        self.work.notify_one();
        Ok(())
    }

    /// The decode thread needs a decoder for `run` now. The job to prepare it, if it still
    /// waits: what this thread is busy with may take long (another clip's file, on a drive that
    /// is asleep), and nothing is lost by opening it there.
    pub fn take_back(&self, run: RunId) -> Option<OpenJob> {
        let mut desk = self.desk();
        let waits = |t: &Task| matches!(t, Task::Open(job) if job.ticket.run == run);
        let i = desk.tasks.iter().position(waits)?;
        match desk.tasks.remove(i)? {
            Task::Open(job) => Some(*job),
            Task::Resolve(_) => None,
        }
    }

    /// The thread ended or is about to: nothing more is answered.
    pub fn is_closed(&self) -> bool {
        self.desk().closed
    }

    /// Loads a LUT into the engine's cache.
    pub fn load_lut(&self, path: PathBuf) {
        let mut desk = self.desk();
        if desk.closed || desk.luts.contains(&path) {
            return;
        }
        desk.luts.push(path);
        drop(desk);
        self.lut_work.notify_one();
    }

    /// The replies since the last call.
    pub fn take_replies(&self) -> Vec<Reply> {
        let mut desk = self.desk();
        let replies = std::mem::take(&mut desk.replies);
        for r in &replies {
            if let Reply::Resolved {
                media, revision, ..
            } = r
            {
                desk.resolving.retain(|k| k != &(*media, *revision));
            }
        }
        replies
    }

    /// Waits for a reply, until `control` is cancelled ([`Shared::cancel`] wakes it).
    pub fn wait(&self, control: &DecodeControl) -> Waited {
        let mut desk = self.desk();
        loop {
            if !desk.replies.is_empty() {
                return Waited::Answered;
            }
            if control.is_cancelled() {
                return Waited::Cancelled;
            }
            if desk.closed {
                return Waited::Closed;
            }
            desk = self.answered.wait(desk).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wakes the decode thread if it waits, after its control was cancelled.
    pub fn wake(&self) {
        // Under the lock, so a wait that checked just before can't miss it.
        drop(self.desk());
        self.answered.notify_all();
    }

    /// Ends the thread once it is done with what it is doing, and drops what waits (decoders
    /// waiting to be positioned close with it).
    pub fn close(&self) {
        let tasks = {
            let mut desk = self.desk();
            desk.closed = true;
            desk.resolving.clear();
            std::mem::take(&mut desk.tasks)
        };
        self.work.notify_all();
        self.lut_work.notify_all();
        self.answered.notify_all();
        // Closing decoders can take a while; not under the lock.
        drop(tasks);
    }

    fn next(&self) -> Option<Task> {
        let mut desk = self.desk();
        loop {
            if desk.closed {
                return None;
            }
            if let Some(task) = desk.tasks.pop_front() {
                if let Task::Resolve(l) = &task {
                    let key = (l.media, l.revision);
                    desk.resolving.push(key);
                }
                return Some(task);
            }
            desk = self.work.wait(desk).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn next_lut(&self) -> Option<PathBuf> {
        let mut desk = self.desk();
        loop {
            if desk.closed {
                return None;
            }
            if let Some(path) = desk.luts.last() {
                return Some(path.clone());
            }
            desk = (self.lut_work.wait(desk)).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Closes the opener when one of its threads ends, even by a panic in a provider or resolver, so the
/// decode thread never waits for an answer that can't come.
struct Gone<'a>(&'a Shared);

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        self.0.opener.close();
        self.0.lock().replies = true;
        self.0.decode_cv.notify_all();
    }
}

pub(super) fn opener_loop(shared: &Shared) {
    let _gone = Gone(shared);
    while let Some(task) = shared.opener.next() {
        let reply = match task {
            Task::Resolve(l) => Reply::Resolved {
                media: l.media,
                revision: l.revision,
                source: l.resolver.preview(l.media, l.ceiling).map(Box::new),
            },
            // A job whose run ended meanwhile is skipped, and stops between its steps; the
            // session it was given comes back.
            Task::Open(job) => {
                Reply::Opened(Box::new(open_run(*job, &shared.providers, &|_| false)))
            }
        };
        shared.opener.desk().replies.push(reply);
        shared.opener.answered.notify_all();
        shared.lock().replies = true;
        shared.decode_cv.notify_all();
    }
}

/// Loads LUTs, on a thread of its own: a grade on screen doesn't wait for a file that is slow to
/// open, nor a cut for a LUT.
pub(super) fn lut_loop(shared: &Shared) {
    let _gone = Gone(shared);
    while let Some(path) = shared.opener.next_lut() {
        // Unreadable is an answer too: the grade goes on without its LUT.
        let before = shared.luts.peek(&path);
        let now = shared.luts.get(&path);
        let is_news = !before.is_some_and(|b| same_lut(b.as_ref(), now.as_ref()));
        {
            let mut desk = shared.opener.desk();
            desk.luts.retain(|p| *p != path);
            if !is_news {
                // Whoever waits for it asked before it was loaded first, and was told.
                continue;
            }
            desk.replies.push(Reply::LutLoaded);
        }
        shared.opener.answered.notify_all();
        {
            let mut st = shared.lock();
            st.replies = true;
            st.luts_loaded += 1;
            st.redraw = true;
        }
        shared.wake_all();
    }
}
