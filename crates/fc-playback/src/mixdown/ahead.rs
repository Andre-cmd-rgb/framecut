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
    round: u64,
    source: Arc<Source>,
    /// One that is open already and only has to go there.
    reader: Option<Reader>,
    /// The samples to decode, the first being where the clip starts.
    needs: Range<i64>,
}

/// A source and the reader that was made ready for it, or why it couldn't be.
pub(crate) struct Opened {
    pub source: Arc<Source>,
    /// The first sample it was asked for.
    from: i64,
    /// The reader, and whether it had to seek.
    pub reader: Result<(Reader, bool), MediaError>,
}

/// The current round. Requests of earlier rounds are out of date: they are skipped, and their
/// readers closed on the thread. Held only while an answer is sent or the round changes, so
/// no answer of an old round is ever left behind with its file open.
#[derive(Clone, Default)]
struct Round(Arc<Mutex<u64>>);

impl Round {
    fn lock(&self) -> MutexGuard<'_, u64> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// See the module docs.
#[derive(Default)]
pub(crate) struct Ahead {
    thread: Option<(Sender<Request>, Receiver<Opened>)>,
    /// The thread couldn't be started, or ended: decoders are opened when they are needed.
    gone: bool,
    /// The requests of this round not answered yet: sources and first samples.
    asked: Vec<(Arc<Source>, i64)>,
    round: Round,
}

fn run(
    providers: &ProviderRegistry,
    round: &Round,
    requests: &Receiver<Request>,
    replies: &Sender<Opened>,
) {
    while let Ok(r) = requests.recv() {
        if r.round != *round.lock() {
            continue;
        }
        let from = r.needs.start;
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
            from,
        };
        let current = round.lock();
        if r.round == *current && replies.send(opened).is_err() {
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
            let (providers, round) = (providers.clone(), self.round.clone());
            let started = std::thread::Builder::new()
                .name("framecut-audio-open".into())
                .spawn(move || run(&providers, &round, &inbox, &outbox));
            match started {
                Ok(_) => self.thread = Some((requests, replies)),
                Err(_) => self.gone = true,
            }
        }
        let Some((requests, _)) = &self.thread else {
            return;
        };
        let from = needs.start;
        let request = Request {
            round: *self.round.lock(),
            source: Arc::clone(source),
            reader,
            needs,
        };
        if requests.send(request).is_ok() {
            self.asked.push((Arc::clone(source), from));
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
        let near = u64::from(source.format.sample_rate / 100);
        self.asked
            .iter()
            .any(|(s, at)| **s == *source && at.abs_diff(from) <= near)
    }

    /// The next answer: one that is there, or with `wait` also one still to come.
    pub fn next(&mut self, wait: bool) -> Option<Opened> {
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
                let this = |(s, at): &(Arc<Source>, i64)| *s == opened.source && *at == opened.from;
                if let Some(i) = self.asked.iter().position(this) {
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
        let mut round = self.round.lock();
        *round += 1;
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
