//! Waveforms of the project's sound: which are wanted, how far each one is, and the pictures of
//! them the timeline draws ([`crate::ui::wave_tiles`]).
//!
//! The work is done by [`WaveformService`], which keeps what it worked out on disk. Sound on
//! screen is asked for as visible, and the rest of the project's in the background, so its
//! waveforms are there before it is used. How much of either runs at once is decided in
//! `work_shares.rs`: on battery only what is on screen, nothing while playback is at risk.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use fc_catalog::{CatalogEntry, FileStamp};
use fc_core::{MediaId, Time};
use fc_media::ProviderRegistry;
use fc_power::{PowerProfile, Workers};
use fc_waveform::{
    Waveform, WaveformEvent, WaveformPriority, WaveformService, WaveformSpec, WaveformTicket,
};
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{Context, SharedString, Task, Window};

use crate::ui::wave_tiles::{TileStore, WaveView};
use crate::work_shares::Asked;
use crate::workspace::Workspace;

/// A zoom draws the waveforms it has, stretched, until this long after its last step.
const ZOOM_SETTLE: Duration = Duration::from_millis(120);
/// Waveforms that finish one after another are drawn together: the first at once, the next ones
/// after this long, which doubles to the longer one while they keep coming.
const TOGETHER: (Duration, Duration) = (Duration::from_millis(50), Duration::from_millis(400));
/// Bytes of finished waveforms kept in memory; what is on screen stays, whatever it takes.
/// An hour of stereo takes about 11 MB.
const MEMORY: usize = 64 << 20;

/// A clip's sound: the stream to read, the file as it was when the catalog read it, and where
/// source time zero is on its clock.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundSource {
    spec: WaveformSpec,
    file: FileStamp,
    zero: Time,
}

impl SoundSource {
    /// Whether `other` is the same sound: the same stream of a file that didn't change.
    fn same_sound(&self, other: &SoundSource) -> bool {
        self.spec == other.spec && self.file == other.file
    }
}

/// The sound of `entry`: always the original's, so a proxy that is paired or switched later
/// doesn't have it summarized again. `None` when it has none.
pub fn sound_of(entry: &CatalogEntry) -> Option<SoundSource> {
    let description = &entry.original.description;
    let (stream, _) = description.audio()?;
    let mut spec = WaveformSpec::for_stream(description, stream.index)?;
    spec.path = entry.path().to_path_buf();
    // Under a picture, source times count from its first frame; on its own, from the
    // sound's first sample.
    let zero = match entry.original.video() {
        Some((video, _)) => video.start,
        None => stream.start,
    };
    Some(SoundSource {
        spec,
        file: entry.original.stamp,
        zero: zero.unwrap_or(Time::ZERO),
    })
}

/// How far a waveform is.
#[derive(Debug, Clone)]
enum State {
    /// Asked for; nothing heard yet.
    Waiting,
    /// The part of the stream that is summarized, 0 to 1.
    Decoding(f64),
    /// Finished and on disk, read back when it is wanted.
    Stored,
    Ready(Arc<Waveform>),
    Failed(SharedString),
}

struct Entry {
    source: SoundSource,
    ticket: WaveformTicket,
    priority: WaveformPriority,
    state: State,
    /// Tells the pictures of this sound from those of another file's.
    serial: u64,
    /// When it was last on screen, for giving its memory back.
    seen: u64,
}

impl Entry {
    fn working(&self) -> bool {
        matches!(self.state, State::Waiting | State::Decoding(_))
    }

    fn set_priority(&mut self, priority: WaveformPriority) {
        if self.priority != priority {
            self.priority = priority;
            if self.working() {
                self.ticket.set_priority(priority);
            }
        }
    }
}

/// A finished waveform to draw.
#[derive(Debug, Clone)]
pub struct ReadyWave {
    pub waveform: Arc<Waveform>,
    /// The same for the same sound, also after it was read back from disk.
    pub serial: u64,
    /// Where source time zero is on its clock.
    pub zero: Time,
}

/// What to draw for a clip's sound.
#[derive(Debug, Clone)]
pub enum Sound {
    /// Only the quiet line in the middle, brighter over the part (0 to 1) that is done.
    Line(f64),
    Failed(SharedString),
    Wave(ReadyWave),
}

/// The waveforms asked for, by media. Holds no UI types, so tests drive it.
pub struct WaveformJobs {
    service: WaveformService,
    /// Whether finished waveforms are kept on disk: without that, working ahead is wasted.
    keeps: bool,
    entries: HashMap<MediaId, Entry>,
    tickets: HashMap<u64, MediaId>,
    serial: u64,
    clock: u64,
}

impl WaveformJobs {
    pub fn new(
        providers: ProviderRegistry,
        cache: Option<&Path>,
        power: &PowerProfile,
    ) -> (WaveformJobs, Receiver<WaveformEvent>) {
        let (service, events) = WaveformService::new(providers, cache, power);
        let jobs = WaveformJobs {
            service,
            keeps: cache.is_some(),
            entries: HashMap::new(),
            tickets: HashMap::new(),
            serial: 0,
            clock: 0,
        };
        (jobs, events)
    }

    /// What is on screen now: asks for the waveforms of `seen`, lets the work for everything
    /// else wait, and gives memory back.
    pub fn on_screen<'a>(&mut self, seen: impl IntoIterator<Item = &'a CatalogEntry>) {
        self.clock += 1;
        for entry in seen {
            if let Some(source) = sound_of(entry) {
                self.want(entry.id, source, WaveformPriority::Visible);
            }
        }
        for entry in self.entries.values_mut().filter(|e| e.seen != self.clock) {
            entry.set_priority(WaveformPriority::Background);
        }
        self.trim_memory(MEMORY);
    }

    /// The project's media: asks for what is new in the background and withdraws what is gone.
    pub fn in_project<'a>(&mut self, all: impl IntoIterator<Item = &'a CatalogEntry>) {
        let mut here = HashSet::new();
        for entry in all {
            let known = self.entries.get(&entry.id).map(|e| &e.source);
            if known.is_some_and(|s| s.spec.path == entry.path() && s.file == entry.original.stamp)
            {
                here.insert(entry.id);
            } else if let Some(source) = sound_of(entry) {
                here.insert(entry.id);
                if self.keeps {
                    self.want(entry.id, source, WaveformPriority::Background);
                }
            }
        }
        self.retain(|media| here.contains(&media));
    }

    fn want(&mut self, media: MediaId, source: SoundSource, priority: WaveformPriority) {
        let visible = priority == WaveformPriority::Visible;
        let mut serial = None;
        if let Some(entry) = self.entries.get_mut(&media) {
            if visible {
                entry.seen = self.clock;
            }
            if entry.source.same_sound(&source) {
                entry.source.zero = source.zero;
                if !(visible && matches!(entry.state, State::Stored)) {
                    if visible {
                        entry.set_priority(priority);
                    }
                    return;
                }
                serial = Some(entry.serial);
            }
            // Read back from disk, or another file under the same media (relinked, or
            // changed in place).
            self.forget(media);
        }
        let serial = serial.unwrap_or_else(|| {
            self.serial += 1;
            self.serial
        });
        let ticket = self.service.request(source.spec.clone(), priority);
        self.tickets.insert(ticket.id(), media);
        self.entries.insert(
            media,
            Entry {
                source,
                ticket,
                priority,
                state: State::Waiting,
                serial,
                seen: if visible { self.clock } else { 0 },
            },
        );
    }

    /// The files of `media` were just read: one whose waveform failed, because its drive was
    /// away for instance, is worth another try.
    pub fn file_read(&mut self, media: MediaId) {
        let failed = |e: &Entry| matches!(e.state, State::Failed(_));
        if self.entries.get(&media).is_some_and(failed) {
            self.forget(media);
        }
    }

    fn forget(&mut self, media: MediaId) {
        if let Some(entry) = self.entries.remove(&media) {
            entry.ticket.cancel();
            self.tickets.remove(&entry.ticket.id());
        }
    }

    /// Withdraws everything whose media `keep` says is gone.
    fn retain(&mut self, keep: impl Fn(MediaId) -> bool) {
        let gone: Vec<MediaId> = self.entries.keys().copied().filter(|m| !keep(*m)).collect();
        for media in gone {
            self.forget(media);
        }
    }

    /// Lets go of waveforms that are off screen, the longest unseen first, until the rest
    /// take at most `budget` bytes. They are read back from disk when they are seen again.
    fn trim_memory(&mut self, budget: usize) {
        if !self.keeps {
            return;
        }
        let bytes = |e: &Entry| match &e.state {
            State::Ready(w) => w.memory_bytes(),
            _ => 0,
        };
        let mut held: usize = self.entries.values().map(bytes).sum();
        while held > budget {
            let oldest = self
                .entries
                .values_mut()
                .filter(|e| e.seen != self.clock && bytes(e) > 0)
                .min_by_key(|e| e.seen);
            let Some(entry) = oldest else {
                break;
            };
            held -= bytes(entry);
            entry.state = State::Stored;
        }
    }

    /// Takes a report. Whether it changes what is on screen.
    pub fn apply(&mut self, event: WaveformEvent) -> bool {
        // The last reports of a cancelled request may still come.
        let Some(entry) = self
            .tickets
            .get(&event.ticket())
            .and_then(|media| self.entries.get_mut(media))
        else {
            return false;
        };
        let visible = entry.priority == WaveformPriority::Visible;
        let fraction = event.fraction();
        entry.state = match event {
            WaveformEvent::Progress { .. } => match fraction {
                Some(done) => State::Decoding(done),
                None => return false,
            },
            WaveformEvent::Ready { waveform, .. } if visible || !self.keeps => {
                State::Ready(waveform)
            }
            WaveformEvent::Ready { .. } => State::Stored,
            WaveformEvent::Failed { error, .. } => {
                log::warn!(
                    "no waveform for {}: {error}",
                    display_name(&entry.source.spec.path)
                );
                State::Failed(error.into())
            }
        };
        visible
    }

    pub fn sound(&self, media: MediaId) -> Sound {
        let entry = self.entries.get(&media);
        match entry.map(|e| (&e.state, e)) {
            Some((State::Ready(waveform), entry)) => Sound::Wave(ReadyWave {
                waveform: Arc::clone(waveform),
                serial: entry.serial,
                zero: entry.source.zero,
            }),
            Some((State::Decoding(done), _)) => Sound::Line(*done),
            Some((State::Failed(why), _)) => Sound::Failed(why.clone()),
            _ => Sound::Line(0.0),
        }
    }
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// The timeline's waveforms.
pub struct Waveforms {
    jobs: WaveformJobs,
    /// Whether the timeline shows them (a setting).
    pub on: bool,
    pub(crate) tiles: RefCell<TileStore>,
    /// Sound drawn by the rebuild of the lanes under way.
    seen: RefCell<HashSet<MediaId>>,
    /// The catalog the background requests were made for.
    library_rev: Option<u64>,
    zoom: ZoomSettle,
    settle: Option<Task<()>>,
    /// Playback is at risk: no new pictures.
    held: bool,
    /// Bumped with every change of the above that shows, for the cached lanes.
    rev: u64,
    _events: Task<()>,
}

/// The zoom the pictures are drawn at, which trails the timeline's while that is changing.
#[derive(Debug, Default)]
struct ZoomSettle {
    now: f64,
    settled: f64,
    /// The zoom a timer waits for to stay.
    waiting: Option<f64>,
}

impl ZoomSettle {
    /// The timeline is drawn at `zoom`; without any `pictures` to stretch there is nothing
    /// to wait for.
    fn draw_at(&mut self, zoom: f64, pictures: bool) {
        self.now = zoom;
        if !pictures {
            self.settled = zoom;
        }
    }

    /// Whether a timer has to start: the zoom moved since the last one did. The caller drops
    /// that one.
    fn wait(&mut self) -> bool {
        let wanted = (self.now != self.settled).then_some(self.now);
        let start = wanted.is_some() && self.waiting != wanted;
        self.waiting = wanted;
        start
    }

    fn settle(&mut self) {
        self.settled = self.now;
        self.waiting = None;
    }
}

impl Waveforms {
    pub fn new(
        providers: ProviderRegistry,
        cache: Option<PathBuf>,
        power: &PowerProfile,
        on: bool,
        cx: &mut Context<Workspace>,
    ) -> Waveforms {
        let (jobs, results) = WaveformJobs::new(providers, cache.as_deref(), power);
        let (tx, rx) = unbounded();
        forward(results, tx);
        Waveforms {
            jobs,
            on,
            tiles: RefCell::default(),
            seen: RefCell::default(),
            library_rev: None,
            zoom: ZoomSettle::default(),
            settle: None,
            held: false,
            rev: 0,
            _events: listen(rx, cx),
        }
    }

    /// Changes whenever the lanes would draw their sound differently.
    pub fn key(&self) -> u64 {
        self.rev
    }

    /// How many files are worked out at once from now on (see `work_shares.rs`).
    pub fn set_workers(&self, workers: Workers) {
        self.jobs.service.set_workers(workers);
    }

    /// Tells `asked` what is to be worked out, now and whenever that changes.
    pub fn follow_demand(&self, asked: &UnboundedSender<Asked>) {
        let asked = asked.clone();
        self.jobs.service.on_demand(move |workers| {
            // Nobody listens any more only when Framecut is ending.
            let _ = asked.unbounded_send(Asked::Waveforms(workers));
        });
    }

    /// While playback is at risk, the lanes make do with the pictures they have.
    pub fn hold(&mut self, held: bool) {
        if self.held != held {
            self.held = held;
            self.rev += 1;
        }
    }

    /// Withdraws everything: another project was opened, or the waveforms are off.
    pub fn clear(&mut self) {
        self.jobs.retain(|_| false);
        self.library_rev = None;
        self.rev += 1;
    }

    /// See [`WaveformJobs::file_read`].
    pub fn file_read(&mut self, media: MediaId) {
        self.jobs.file_read(media);
    }

    /// The sound of `media`, for a clip on screen.
    pub(crate) fn show(&self, media: MediaId) -> Sound {
        if !self.on {
            return Sound::Line(0.0);
        }
        self.seen.borrow_mut().insert(media);
        self.jobs.sound(media)
    }

    /// Which pictures to draw with.
    pub(crate) fn view(&self) -> WaveView {
        let zoom = &self.zoom;
        WaveView {
            zoom: zoom.settled,
            stretch: zoom.now / zoom.settled,
            // A zoom under way, and playback at risk, leave no time for new ones.
            draw_new: !self.held && zoom.now == zoom.settled,
        }
    }
}

/// Moves the service's reports to the UI's channel, blocking on its own thread.
fn forward(from: Receiver<WaveformEvent>, to: UnboundedSender<WaveformEvent>) {
    let spawned = std::thread::Builder::new()
        .name("framecut-waveform-events".into())
        .spawn(move || {
            while let Ok(event) = from.recv() {
                if to.unbounded_send(event).is_err() {
                    break;
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("cannot start framecut-waveform-events: {e}");
    }
}

fn listen(events: UnboundedReceiver<WaveformEvent>, cx: &mut Context<Workspace>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let executor = cx.background_executor().clone();
        let apply = |batch: Vec<WaveformEvent>| {
            this.update(cx, |this, cx| {
                let mut changed = false;
                for event in batch {
                    changed |= this.waves.jobs.apply(event);
                }
                if changed {
                    this.waves.rev += 1;
                    cx.notify();
                }
                changed
            })
            .ok()
        };
        in_batches(events, apply, |pause| executor.timer(pause)).await;
    })
}

/// Hands `events` on in batches, a few a second at most while they redraw the lanes (see
/// [`TOGETHER`]). `apply` says whether they do, or `None` to stop (the UI is gone). Waits for
/// nothing once no more come.
async fn in_batches<E, F: Future<Output = ()>>(
    mut events: UnboundedReceiver<E>,
    mut apply: impl FnMut(Vec<E>) -> Option<bool>,
    mut wait: impl FnMut(Duration) -> F,
) {
    let mut pause = TOGETHER.0;
    let mut next = events.next().await;
    while let Some(event) = next {
        let mut batch = vec![event];
        while let Ok(event) = events.try_recv() {
            batch.push(event);
        }
        let Some(redrawn) = apply(batch) else { break };
        if redrawn {
            wait(pause).await;
            if let Ok(event) = events.try_recv() {
                pause = (pause * 2).min(TOGETHER.1);
                next = Some(event);
                continue;
            }
        }
        pause = TOGETHER.0;
        next = events.next().await;
    }
}

impl Workspace {
    /// The lanes are about to be built at the timeline's zoom.
    pub(crate) fn begin_waves(&mut self) {
        let waves = &mut self.waves;
        let tiles = waves.tiles.get_mut();
        waves
            .zoom
            .draw_at(self.tl.scale.px_per_frame, !tiles.is_empty());
        waves.seen.get_mut().clear();
        tiles.begin();
    }

    /// The lanes are built: asks for the sound they show, and gives back the pictures they no
    /// longer do.
    pub(crate) fn finish_waves(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let waves = &mut self.waves;
        for image in waves.tiles.get_mut().take_dropped() {
            // It fails only for a picture that was never drawn.
            let _ = window.drop_image(image);
        }
        if waves.zoom.wait() {
            waves.settle = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ZOOM_SETTLE).await;
                let _ = this.update(cx, |this, cx| {
                    this.waves.zoom.settle();
                    this.waves.rev += 1;
                    cx.notify();
                });
            }));
        } else if waves.zoom.waiting.is_none() {
            waves.settle = None;
        }
        if !waves.on {
            return;
        }
        let catalog = &self.library.catalog;
        let seen = std::mem::take(waves.seen.get_mut());
        waves
            .jobs
            .on_screen(seen.iter().filter_map(|m| catalog.get(*m)));
        if waves.library_rev != Some(self.library_rev) {
            waves.library_rev = Some(self.library_rev);
            waves.jobs.in_project(catalog.entries());
        }
    }

    pub fn toggle_waveforms(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.waves.on = !self.waves.on;
        self.waves.clear();
        self.save_settings();
        let state = if self.waves.on { "on" } else { "off" };
        self.show_message(format!("Waveforms {state}"), false, cx);
    }
}

#[cfg(test)]
mod tests {
    use fc_catalog::Catalog;

    use super::*;
    use crate::testing::{TempDir, importer, registry};

    fn plugged_in() -> PowerProfile {
        fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        )
    }

    /// Writes a mono 48 kHz WAV of `samples`.
    fn write_wav(path: &Path, samples: &[i16]) {
        let data = samples.len() as u32 * 2;
        let mut wav = Vec::with_capacity(44 + data as usize);
        wav.extend(b"RIFF");
        wav.extend((36 + data).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1u16, 1].map(u16::to_le_bytes).concat());
        wav.extend([48_000u32, 96_000].map(u32::to_le_bytes).concat());
        wav.extend([2u16, 16].map(u16::to_le_bytes).concat());
        wav.extend(b"data");
        wav.extend(data.to_le_bytes());
        wav.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        std::fs::write(path, wav).expect("write test sound");
    }

    /// Media with one second of sound each, waveforms cached in the same folder.
    struct Fixture {
        dir: TempDir,
        catalog: Catalog,
        media: Vec<MediaId>,
        jobs: WaveformJobs,
        events: Receiver<WaveformEvent>,
    }

    impl Fixture {
        fn new(name: &str, count: usize) -> Fixture {
            let dir = TempDir::new(name);
            let mut catalog = Catalog::new();
            let mut ids = fc_core::IdAllocator::default();
            let media = (0..count)
                .map(|i| {
                    let path = dir.path().join(format!("{i}.wav"));
                    let tone = [5_000 + i as i16; 48_000];
                    write_wav(&path, &tone);
                    catalog.add(importer().import_clip(&path, None).unwrap(), &mut ids)
                })
                .collect();
            let cache = dir.path().join("cache");
            let (jobs, events) = WaveformJobs::new(registry(), Some(&cache), &plugged_in());
            Fixture {
                dir,
                catalog,
                media,
                jobs,
                events,
            }
        }

        fn show(&mut self, media: &[usize]) {
            let entries = media
                .iter()
                .map(|i| self.catalog.get(self.media[*i]).unwrap());
            self.jobs.on_screen(entries);
        }

        /// Waits for everything asked for. Whether any report changed the screen.
        fn finish(&mut self) -> bool {
            self.jobs.service.wait_idle();
            let mut changed = false;
            for event in self.events.try_iter() {
                changed |= self.jobs.apply(event);
            }
            changed
        }

        fn ready(&self, i: usize) -> Option<ReadyWave> {
            match self.jobs.sound(self.media[i]) {
                Sound::Wave(wave) => Some(wave),
                _ => None,
            }
        }

        fn stored(&self, i: usize) -> bool {
            matches!(self.jobs.entries[&self.media[i]].state, State::Stored)
        }
    }

    #[test]
    fn what_is_on_screen_is_drawn_and_the_rest_prepared() {
        let mut f = Fixture::new("waves-order", 3);
        f.show(&[0]);
        f.jobs.in_project(f.catalog.entries());
        assert!(matches!(f.jobs.sound(f.media[0]), Sound::Line(d) if d == 0.0));
        assert!(f.finish(), "the one on screen changed it");
        let wave = f.ready(0).expect("a waveform");
        assert_eq!(wave.waveform.duration(), Time::from_secs_int(1));
        // The others are on disk, not in memory, until they are seen.
        assert!(f.stored(1) && f.stored(2));
        f.show(&[1]);
        assert!(f.finish());
        assert!(f.ready(1).is_some() && f.stored(2));
        assert_ne!(f.ready(1).unwrap().serial, wave.serial);
        // Showing the same again asks for nothing.
        let asked = f.jobs.tickets.clone();
        f.show(&[1]);
        assert_eq!(f.jobs.tickets, asked);
    }

    #[test]
    fn unseen_waveforms_give_their_memory_back() {
        let mut f = Fixture::new("waves-memory", 2);
        f.show(&[0]);
        f.finish();
        let serial = f.ready(0).unwrap().serial;
        f.show(&[1]);
        f.finish();
        f.jobs.trim_memory(0);
        assert!(f.stored(0), "not on screen");
        assert!(f.ready(1).is_some(), "on screen, over any budget");
        f.show(&[0]);
        assert!(f.finish());
        assert_eq!(f.ready(0).unwrap().serial, serial, "its pictures still fit");
    }

    #[test]
    fn media_that_leaves_or_changes_file_is_asked_for_anew() {
        let mut f = Fixture::new("waves-relink", 2);
        f.show(&[0, 1]);
        f.finish();
        let before = f.ready(0).unwrap();
        // Relinked to another file: other sound, so other pictures.
        let path = f.dir.path().join("other.wav");
        write_wav(&path, &[8_000; 96_000]);
        let id = f.media[0];
        let clip = importer().import_clip(&path, None).unwrap();
        f.catalog.remove(id);
        f.catalog.insert(id, clip).unwrap();
        f.show(&[0, 1]);
        assert!(f.ready(0).is_none());
        f.finish();
        let after = f.ready(0).unwrap();
        assert_ne!(after.serial, before.serial);
        assert_eq!(after.waveform.duration(), Time::from_secs_int(2));
        // Removed: withdrawn, and a late report about it changes nothing.
        let ticket = f.jobs.entries[&id].ticket.id();
        f.catalog.remove(id);
        f.jobs.in_project(f.catalog.entries());
        assert!(matches!(f.jobs.sound(id), Sound::Line(_)));
        let late = WaveformEvent::Failed {
            ticket,
            error: "too late".into(),
        };
        assert!(!f.jobs.apply(late));
        assert_eq!((f.jobs.entries.len(), f.jobs.tickets.len()), (1, 1));
    }

    #[test]
    fn a_failure_says_why() {
        let mut f = Fixture::new("waves-failure", 1);
        std::fs::remove_file(f.dir.path().join("0.wav")).unwrap();
        f.show(&[0]);
        assert!(f.finish());
        let Sound::Failed(why) = f.jobs.sound(f.media[0]) else {
            panic!("no failure");
        };
        assert!(!why.is_empty());
        // It is not tried again with every redraw.
        f.show(&[0]);
        assert!(matches!(f.jobs.sound(f.media[0]), Sound::Failed(_)));
    }

    impl Fixture {
        /// Imports file `i` again, as importing its folder once more does.
        fn read_again(&mut self, i: usize) {
            let path = self.dir.path().join(format!("{i}.wav"));
            let clip = importer().import_clip(&path, None).unwrap();
            self.catalog.relink(self.media[i], clip).unwrap();
            self.jobs.file_read(self.media[i]);
        }
    }

    /// The drive was away while the waveform was worked out, and is back with the media.
    #[test]
    fn a_failure_is_tried_again_when_the_file_was_read_again() {
        let mut f = Fixture::new("waves-retry", 1);
        let path = f.dir.path().join("0.wav");
        let away = f.dir.path().join("away.wav");
        std::fs::rename(&path, &away).unwrap();
        f.show(&[0]);
        f.finish();
        std::fs::rename(&away, &path).unwrap();
        f.read_again(0);
        f.show(&[0]);
        assert!(f.finish());
        assert!(f.ready(0).is_some());
        // One that didn't fail stays as it is.
        let serial = f.ready(0).unwrap().serial;
        f.read_again(0);
        f.show(&[0]);
        assert_eq!(f.ready(0).unwrap().serial, serial);
    }

    /// A sound edited in place, at the same path and as long as before, is drawn as it is now.
    #[test]
    fn a_file_changed_in_place_is_worked_out_again() {
        let mut f = Fixture::new("waves-changed", 1);
        f.show(&[0]);
        f.finish();
        let before = f.ready(0).unwrap();
        let path = f.dir.path().join("0.wav");
        write_wav(&path, &[-9_000; 48_000]);
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(later).unwrap();
        f.read_again(0);
        f.jobs.in_project(f.catalog.entries());
        f.show(&[0]);
        assert!(f.ready(0).is_none(), "the old one is not shown for it");
        assert!(f.finish());
        assert_ne!(f.ready(0).unwrap().serial, before.serial);
    }

    /// What is not on screen waits until it gets a worker, as after the plug is back.
    #[test]
    fn the_rest_waits_for_a_worker() {
        let mut f = Fixture::new("waves-battery", 2);
        let workers = |background| Workers {
            on_screen: 1,
            background,
        };
        f.jobs.service.set_workers(workers(0));
        f.show(&[0]);
        f.jobs.in_project(f.catalog.entries());
        f.finish();
        assert!(f.ready(0).is_some());
        assert_eq!(f.jobs.service.queued(), 1, "the other one waits");
        assert!(!f.stored(1));
        f.jobs.service.set_workers(workers(1));
        f.finish();
        assert!(f.stored(1));
    }

    /// Without a cache folder, work done ahead would be thrown away.
    #[test]
    fn nothing_is_prepared_that_can_not_be_kept() {
        let mut f = Fixture::new("waves-uncached", 2);
        (f.jobs, f.events) = WaveformJobs::new(registry(), None, &plugged_in());
        f.show(&[0]);
        f.jobs.in_project(f.catalog.entries());
        assert_eq!(f.jobs.entries.len(), 1);
        f.finish();
        f.show(&[]);
        f.jobs.trim_memory(0);
        assert!(
            f.ready(0).is_some(),
            "there is nowhere to read it back from"
        );
    }

    #[test]
    fn progress_shows_and_does_not_outlive_the_job() {
        let mut f = Fixture::new("waves-progress", 1);
        f.show(&[0]);
        let ticket = f.jobs.entries[&f.media[0]].ticket.id();
        let progress = |duration| WaveformEvent::Progress {
            ticket,
            summarized: Time::from_secs_int(1),
            duration,
        };
        assert!(f.jobs.apply(progress(Some(Time::from_secs_int(4)))));
        assert!(matches!(f.jobs.sound(f.media[0]), Sound::Line(d) if d == 0.25));
        assert!(!f.jobs.apply(progress(None)), "of unknown length");
        f.finish();
        assert!(f.ready(0).is_some());
    }

    /// A project opened with everything in view: its sound arrives file by file.
    #[test]
    fn waveforms_that_arrive_in_a_row_are_drawn_together() {
        let (tx, rx) = unbounded();
        let batches = RefCell::new(Vec::new());
        let pauses = RefCell::new(Vec::new());
        // One every 25 ms for two seconds, then one on its own.
        let sent = std::cell::Cell::new(1);
        tx.unbounded_send(0).unwrap();
        let wait = |pause: Duration| {
            pauses.borrow_mut().push(pause.as_millis());
            for _ in 0..pause.as_millis() / 25 {
                if sent.get() < 80 {
                    tx.unbounded_send(sent.get()).unwrap();
                    sent.set(sent.get() + 1);
                }
            }
            std::future::ready(())
        };
        let apply = |batch: Vec<i32>| {
            batches.borrow_mut().push(batch.len());
            Some(true)
        };
        let mut events = std::pin::pin!(in_batches(rx, apply, wait));
        let mut poll = || {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            events.as_mut().poll(&mut cx).is_ready()
        };
        assert!(!poll(), "waiting for the next");
        assert_eq!(*batches.borrow(), [1, 2, 4, 8, 16, 16, 16, 16, 1]);
        assert_eq!(pauses.borrow()[..5], [50, 100, 200, 400, 400]);
        // One that comes later is drawn at once again.
        tx.unbounded_send(80).unwrap();
        assert!(!poll());
        assert_eq!(batches.borrow().len(), 10);
        assert_eq!(pauses.borrow().last(), Some(&50));
    }

    #[test]
    fn pictures_wait_for_the_zoom_to_stay() {
        let mut zoom = ZoomSettle::default();
        zoom.draw_at(4.0, false);
        assert!(!zoom.wait(), "nothing to stretch");
        zoom.draw_at(6.0, true);
        assert!(zoom.wait());
        assert_eq!((zoom.now, zoom.settled), (6.0, 4.0));
        // The lanes are rebuilt for another reason: the timer runs on.
        zoom.draw_at(6.0, true);
        assert!(!zoom.wait());
        assert!(zoom.waiting.is_some());
        zoom.draw_at(8.0, true);
        assert!(zoom.wait(), "another step starts it over");
        zoom.settle();
        assert_eq!(zoom.settled, 8.0);
        zoom.draw_at(8.0, true);
        assert!(!zoom.wait());
        // Back before it settled: nothing left to wait for.
        zoom.draw_at(9.0, true);
        zoom.wait();
        zoom.draw_at(8.0, true);
        assert!(!zoom.wait() && zoom.waiting.is_none());
    }
}
