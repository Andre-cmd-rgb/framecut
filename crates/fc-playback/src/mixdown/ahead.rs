//! Opening the decoders of clips that come up soon, on a thread of its own.
//!
//! Opening a file and finding a place in it can take longer than the sound queued for the
//! device lasts (a slow disk, several files at one cut), so playback asks for decoders a
//! while before their clips are heard. They arrive positioned, with their first samples
//! decoded. The thread starts with the first request and sleeps between requests.

use std::ops::Range;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard};

use fc_media::{MediaError, ProviderRegistry};

use super::program::Source;
use super::reader::Reader;

/// One reader to get ready.
struct Request {
    id: u64,
    round: u64,
    source: Arc<Source>,
    /// One that is open already and only has to go there.
    reader: Option<Reader>,
    /// The samples to decode, the first being where the clip starts.
    needs: Range<i64>,
}

/// A source and the reader that was made ready for it, or why it couldn't be.
pub(crate) struct Opened {
    id: u64,
    pub source: Arc<Source>,
    /// The reader, and whether it had to seek.
    pub reader: Result<(Reader, bool), MediaError>,
}

/// What the thread is to skip, and how far it got.
#[derive(Default)]
struct Progress {
    /// Requests of earlier rounds are out of date: they are skipped, and their readers closed
    /// on the thread.
    round: u64,
    /// The latest request taken up. They have increasing ids and are taken up in order.
    started: u64,
    /// Whether the thread is still at work on that one.
    busy: bool,
    /// Requests of this round that were taken back.
    taken_back: Vec<u64>,
}

/// Held only while a request is taken up or back, an answer is sent or the round changes, so
/// no answer of an old round is ever left behind with its file open.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Progress>>);

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Progress> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A request not answered yet: a source and the first sample needed.
struct Asked {
    id: u64,
    source: Arc<Source>,
    from: i64,
}

impl Asked {
    /// Whether this is for `source` from about sample `from`.
    fn fits(&self, source: &Source, from: i64) -> bool {
        let near = u64::from(source.format.sample_rate / 100);
        *self.source == *source && self.from.abs_diff(from) <= near
    }
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct Ahead {
    thread: Option<(Sender<Request>, Receiver<Opened>)>,
    /// The thread couldn't be started, or ended: decoders are opened when they are needed.
    gone: bool,
    /// The requests of this round not answered yet.
    asked: Vec<Asked>,
    /// The latest request's id.
    last: u64,
    shared: Shared,
}

fn run(
    providers: &ProviderRegistry,
    shared: &Shared,
    requests: &Receiver<Request>,
    replies: &Sender<Opened>,
) {
    while let Ok(r) = requests.recv() {
        {
            let mut p = shared.lock();
            if r.round != p.round {
                continue;
            }
            p.started = r.id;
            if let Some(i) = p.taken_back.iter().position(|id| *id == r.id) {
                p.taken_back.swap_remove(i);
                continue;
            }
            p.busy = true;
        }
        let reader = match r.reader {
            Some(reader) => Ok(reader),
            None => Reader::open(providers, Arc::clone(&r.source)),
        };
        let opened = Opened {
            reader: reader.and_then(|mut reader| {
                let sought = reader.cover(r.needs, 0)?;
                Ok((reader, sought))
            }),
            source: r.source,
            id: r.id,
        };
        let mut p = shared.lock();
        p.busy = false;
        if r.round == p.round && replies.send(opened).is_err() {
            return;
        }
    }
}

impl Ahead {
    /// Asks for a reader of `source` that has the samples `needs`: `reader` if there is one to
    /// spare, else a new one.
    pub fn ask(
        &mut self,
        providers: &ProviderRegistry,
        source: &Arc<Source>,
        reader: Option<Reader>,
        needs: Range<i64>,
    ) {
        if self.thread.is_none() && !self.gone {
            let (requests, inbox) = channel();
            let (outbox, replies) = channel();
            let (providers, shared) = (providers.clone(), self.shared.clone());
            let started = std::thread::Builder::new()
                .name("framecut-audio-open".into())
                .spawn(move || run(&providers, &shared, &inbox, &outbox));
            match started {
                Ok(_) => self.thread = Some((requests, replies)),
                Err(_) => self.gone = true,
            }
        }
        let Some((requests, _)) = &self.thread else {
            return;
        };
        let from = needs.start;
        self.last += 1;
        let id = self.last;
        let request = Request {
            id,
            round: self.shared.lock().round,
            source: Arc::clone(source),
            reader,
            needs,
        };
        if requests.send(request).is_ok() {
            let source = Arc::clone(source);
            self.asked.push(Asked { id, source, from });
        } else {
            self.lost();
        }
    }

    /// Requests not answered yet.
    pub fn asked(&self) -> usize {
        self.asked.len()
    }

    /// Whether a reader of `source` that starts at about sample `from` is on its way.
    pub fn expects(&self, source: &Source, from: i64) -> bool {
        self.asked.iter().any(|a| a.fits(source, from))
    }

    /// Waits for the reader of `source` that starts at about sample `from`, if one is on its
    /// way and nothing else comes before it: that is further along than starting now. Any
    /// answer that is there first is returned; ask again then. `None` if there is nothing to
    /// wait for. A request behind another is taken back: the thread may be stuck for long with
    /// a file on a drive that doesn't answer, which nobody else should have to wait for.
    pub fn wait_for(&mut self, source: &Source, from: i64) -> Option<Opened> {
        let i = self.asked.iter().position(|a| a.fits(source, from))?;
        let id = self.asked[i].id;
        let mut p = self.shared.lock();
        let before = |a: &Asked| (p.started + 1..id).contains(&a.id);
        if id > p.started && (p.busy || self.asked.iter().any(before)) {
            p.taken_back.push(id);
            self.asked.swap_remove(i);
            return None;
        }
        drop(p);
        self.answer(true)
    }

    /// The next answer that is there.
    pub fn next(&mut self) -> Option<Opened> {
        self.answer(false)
    }

    /// The next answer: one that is there, or with `wait` also one still to come.
    fn answer(&mut self, wait: bool) -> Option<Opened> {
        if self.asked.is_empty() {
            return None;
        }
        let (_, replies) = self.thread.as_ref()?;
        let answer = if wait {
            replies.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            replies.try_recv()
        };
        match answer {
            Ok(opened) => {
                if let Some(i) = self.asked.iter().position(|a| a.id == opened.id) {
                    self.asked.swap_remove(i);
                }
                Some(opened)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.lost();
                None
            }
        }
    }

    /// Forgets every request, and the answers nobody took.
    pub fn cancel(&mut self) {
        if self.asked.is_empty() {
            return;
        }
        self.asked.clear();
        let mut p = self.shared.lock();
        p.round += 1;
        p.taken_back.clear();
        if let Some((_, replies)) = &self.thread {
            while replies.try_recv().is_ok() {}
        }
    }

    /// The thread ended (a decoder panicked in it).
    fn lost(&mut self) {
        self.thread = None;
        self.asked.clear();
        self.gone = true;
    }
}
