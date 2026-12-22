//! The opener thread: the slow work ahead of the decode thread.
//!
//! It resolves media to files (which may probe them), opens and positions decoders for
//! upcoming cuts, and loads LUT files. The decode thread takes its answers between frames; it
//! waits for one only when it reached a clip whose media or decoder is being prepared right
//! then, since starting over would take longer and cost a second decoder.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use fc_core::MediaId;
use fc_media::DecodeControl;
use fc_power::PreviewCeiling;

use super::Shared;
use crate::plan::{OpenJob, OpenReply, open_run};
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
    LoadLut(PathBuf),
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
    /// LUTs asked for and not loaded yet.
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

    /// Loads a LUT into the engine's cache, before anything else that waits: a picture on
    /// screen is waiting for it.
    pub fn load_lut(&self, path: PathBuf) {
        let mut desk = self.desk();
        if desk.closed || desk.luts.contains(&path) {
            return;
        }
        desk.luts.push(path.clone());
        desk.tasks.push_front(Task::LoadLut(path));
        drop(desk);
        self.work.notify_one();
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
}

/// Closes the opener when its thread ends, even by a panic in a provider or resolver, so the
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
        let mut lut = None;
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
            Task::LoadLut(path) => {
                // Unreadable is an answer too: the grade goes on without its LUT.
                let _ = shared.luts.get(&path);
                lut = Some(path);
                Reply::LutLoaded
            }
        };
        {
            let mut desk = shared.opener.desk();
            if let Some(path) = &lut {
                desk.luts.retain(|p| p != path);
            }
            desk.replies.push(reply);
        }
        shared.opener.answered.notify_all();
        let mut st = shared.lock();
        st.replies = true;
        if lut.is_some() {
            st.luts_loaded += 1;
            st.redraw = true;
            shared.present_cv.notify_all();
        }
        drop(st);
        shared.decode_cv.notify_all();
    }
}
